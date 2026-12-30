//! The Companion maintenance tools under a maintenance session's own
//! delegation: evidence is bound to the source fingerprint, so an edit
//! expires it and `activate` is refused; `maintenance_inspect` never leaves
//! the approved roots (path or symlink); a review needs an independent
//! child. Needs Docker and git.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::HashMap;
use std::sync::Arc;

use octipus_api::AppState;
use octipus_api::pipeline::Native;
use octipus_api::turn_tools::{AgentRef, Turn, executor};
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const MAINT: &str = "cccccccc-0000-4000-8000-000000000001";
const GOAL: &str = "77777777-7777-4777-8777-777777777777";
const KEY_1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const KEY_2: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2";
const STALE: &str =
    "Activation needs passing tests, build and independent review for the current source";

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

fn turn(agent: &str, root: bool) -> Turn {
    Turn {
        agent: AgentRef::Fixed(agent.into()),
        user_id: ALICE.into(),
        session_id: MAINT.into(),
        workspace_id: Some(WS.into()),
        role: "general".into(),
        root,
        topic: Some("general".into()),
        model_name: None,
        funding: Some("own".into()),
        trigger: "monitor".into(),
        asked: octipus_api::turn_tools::Asked::Nobody,
        companion_revision: None,
    }
}

async fn run(state: &Arc<AppState>, t: Turn, name: &str, args: Value) -> Result<Value, String> {
    let tool = executor(state, t).await.unwrap();
    let out = tool(name, args)
        .unwrap_or_else(|| panic!("{name} is not served"))
        .await?;
    Ok(serde_json::from_str(&out).unwrap_or(Value::String(out)))
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acceptance_is_bound_to_the_source_and_inspect_stays_in_the_roots() {
    let (pg, _url, pool) = common::start_pg().await;
    let files = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside = std::fs::canonicalize(outside.path()).unwrap();
    let root_dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root_dir.path()).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::write(root.join("bin/octi"), "#!/bin/sh\n").unwrap();
    std::fs::write(root.join("a.txt"), "one").unwrap();
    std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("leak.txt")).unwrap();

    let config =
        json!({ "enabled": true, "userId": ALICE, "roots": [root], "allowActivation": true });
    let runtime = octipus_tools::companion::maintenance_runtime(Some(&config), ALICE).unwrap();
    sql(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, context) VALUES
               ('{MAINT}', '{ALICE}', '{WS}', 'webchat', 'm1', 'chat', 'Maintenance',
                '{{\"companionMaintenance\": {{\"binding\": \"{}\", \"authorityRevision\": 4}}}}');
             INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision)
               VALUES ('{ALICE}', '{WS}', true, 'repair', 4);
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state)
               VALUES ('{GOAL}', '{ALICE}', '{WS}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active');
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership)
               VALUES ('{GOAL}', '{MAINT}', 'work', 'owner');
             INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, status, lease_token, lease_until)
               VALUES ('{GOAL}', gen_random_uuid(), '{MAINT}', 'start_session', 'maintain', 'running',
                       gen_random_uuid(), now() + interval '1 hour');
             INSERT INTO agents (id, session_id, user_id, status, parent_agent_id) VALUES
               ('parent', '{MAINT}', '{ALICE}', 'running', NULL),
               ('reviewer', '{MAINT}', '{ALICE}', 'running', 'parent');
             INSERT INTO settings (key, value, value_type, category)
               VALUES ('workspace.rootPath', '{}', 'string', 'test'),
                      ('security.companionMaintenance', '{}', 'json', 'test');",
            runtime.binding,
            files.path().to_string_lossy(),
            config
        ),
    )
    .await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let root_s = root.to_string_lossy().into_owned();
    let implementer = || turn("parent", true);

    // Links out of the root make the source unverifiable: refused outright.
    let refused = run(
        &state,
        implementer(),
        "companion__activate",
        json!({ "requestKey": KEY_1, "root": root_s }),
    )
    .await;
    assert!(
        refused
            .expect_err("escaping links")
            .contains("leaves the root")
    );

    // inspect: inside the roots only, never through a link or `..`.
    let inspect = |path: String| {
        let state = Arc::clone(&state);
        async move {
            run(
                &state,
                turn("reviewer", false),
                "companion__maintenance_inspect",
                json!({ "path": path }),
            )
            .await
        }
    };
    let ok = inspect(format!("{root_s}/a.txt")).await.unwrap();
    assert_eq!(ok["content"], "one");
    let listing = inspect(root_s.clone()).await.unwrap();
    assert!(
        listing["entries"]
            .as_array()
            .unwrap()
            .contains(&json!("a.txt"))
    );
    for escape in [
        format!("{root_s}/link/secret.txt"),
        format!("{root_s}/leak.txt"),
        format!(
            "{root_s}/../{}",
            outside.file_name().unwrap().to_string_lossy()
        ),
        outside.join("secret.txt").to_string_lossy().into_owned(),
    ] {
        let err = inspect(escape.clone()).await.expect_err(&escape);
        assert!(err.contains("outside the workspace"), "{escape}: {err}");
    }
    let past = run(
        &state,
        turn("reviewer", false),
        "companion__maintenance_inspect",
        json!({ "path": format!("{root_s}/a.txt"), "offset": 2_097_153 }),
    )
    .await;
    assert!(past.is_err(), "an offset beyond 2 MiB is refused");

    // Without the escaping links the source verifies, and has no evidence yet.
    std::fs::remove_file(root.join("leak.txt")).unwrap();
    std::fs::remove_file(root.join("link")).unwrap();
    let refused = run(
        &state,
        implementer(),
        "companion__activate",
        json!({ "requestKey": KEY_1, "root": root_s }),
    )
    .await;
    assert_eq!(refused.expect_err("no evidence"), STALE);

    // A review needs an independent child: the root implementer cannot approve.
    let review = |agent: &str, root_agent: bool, passed: bool| {
        let (state, root_s, agent) = (Arc::clone(&state), root_s.clone(), agent.to_owned());
        async move {
            run(
                &state,
                turn(&agent, root_agent),
                "companion__maintenance_review",
                json!({ "root": root_s, "passed": passed, "summary": "reviewed the diff" }),
            )
            .await
        }
    };
    let selfish = review("parent", true, true).await;
    assert!(
        selfish
            .expect_err("root implementer")
            .contains("independent child reviewer")
    );

    // Evidence for the current source: tests, build, then the child's review.
    for kind in ["tests", "build"] {
        let out = run(
            &state,
            implementer(),
            "companion__maintenance_check",
            json!({ "root": root_s, "kind": kind, "command": "true" }),
        )
        .await
        .unwrap();
        assert_eq!(out["passed"], true, "{out}");
    }
    assert_eq!(
        review("reviewer", false, true).await.unwrap()["passed"],
        true
    );
    let receipt = run(
        &state,
        implementer(),
        "companion__activate",
        json!({ "requestKey": KEY_1, "root": root_s }),
    )
    .await
    .unwrap();
    assert_eq!(receipt["status"], "queued", "{receipt}");
    assert_eq!(receipt["authorityRevision"], 4);
    // A retried key returns its own receipt.
    let again = run(
        &state,
        implementer(),
        "companion__activate",
        json!({ "requestKey": KEY_1, "root": root_s }),
    )
    .await
    .unwrap();
    assert_eq!(again["id"], receipt["id"]);

    // A source change expires all three: the same evidence no longer counts.
    std::fs::write(root.join("a.txt"), "two").unwrap();
    let expired = run(
        &state,
        implementer(),
        "companion__activate",
        json!({ "requestKey": KEY_2, "root": root_s }),
    )
    .await;
    assert_eq!(expired.expect_err("expired evidence"), STALE);
    // A check that edits the source while it runs does not pass.
    let edited = run(
        &state,
        implementer(),
        "companion__maintenance_check",
        json!({ "root": root_s, "kind": "tests", "command": "echo three > a.txt" }),
    )
    .await;
    if let Ok(out) = edited {
        assert_eq!(out["passed"], false, "{out}");
    }
    pool.close().await;
    drop(pg);
}

const BOTH: &str = "'start_session', 'run the work'";

/// A claimed action holds its checkout (the nearest `.git`, not the exact
/// path) until it is finished and its workers are gone; another checkout is
/// independent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispatch_claims_a_checkout_until_it_is_released() {
    let (pg, _url, pool) = common::start_pg().await;
    let base = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(base.path()).unwrap();
    for dir in ["one/.git", "one/sub", "two/.git"] {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    let goals = ["1", "2", "3"].map(|n| format!("77777777-7777-4777-8777-77777777777{n}"));
    let sessions = ["1", "2", "3"].map(|n| format!("cccccccc-0000-4000-8000-00000000000{n}"));
    let paths = [base.join("one"), base.join("one/sub"), base.join("two")];
    let mut seed = format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision, options)
           VALUES ('{ALICE}', '{WS}', true, 'coordinate', 1, '{{\"maxConcurrent\": 10}}');"
    );
    for i in 0..3 {
        use std::fmt::Write;
        write!(
            seed,
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, context) VALUES
               ('{s}', '{ALICE}', '{WS}', 'webchat', 'p{i}', 'chat', 'Project', '{{\"devMode\": true, \"projectPath\": \"{p}\"}}');
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state, priority) VALUES ('{g}', '{ALICE}', '{WS}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active', {pri});
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) VALUES ('{g}', '{s}', 'work', 'owner');
             INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message) VALUES ('{g}', gen_random_uuid(), '{s}', {BOTH});",
            s = sessions[i], g = goals[i], p = paths[i].display(), pri = 3 - i
        )
        .unwrap();
    }
    sql(&pool, &seed).await;
    allow(&pool, &base).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let status = |n: usize| {
        let (pool, s) = (pool.clone(), sessions[n].clone());
        async move {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, result FROM companion_actions WHERE session_id = $1::uuid",
            )
            .bind(s)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // The first (highest priority) claims `one`; its sub-directory shares the
    // checkout and waits; `two` is another checkout and runs.
    assert_ne!(status(0).await.0, "queued");
    let (waiting, why) = status(1).await;
    assert_eq!(waiting, "queued");
    assert!(why.unwrap().contains("working in the same folder"));
    assert_ne!(status(2).await.0, "queued");
    let claims: Vec<String> =
        sqlx::query_scalar("SELECT resource FROM companion_claims ORDER BY 1")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        claims,
        [
            format!("checkout:{}", base.join("one").display()),
            format!("checkout:{}", base.join("two").display())
        ]
    );
    // Still held while the receipt is merely unknown and its worker runs…
    sql(
        &pool,
        &format!(
            "UPDATE companion_actions SET status = 'unknown' WHERE session_id = '{s}';
             INSERT INTO agents (id, session_id, user_id, status) VALUES ('w0', '{s}', '{ALICE}', 'running');",
            s = sessions[0]
        ),
    )
    .await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    assert_eq!(status(1).await.0, "queued");
    // …and released once nothing of it runs, unknown or finished.
    sql(
        &pool,
        "UPDATE agents SET status = 'completed' WHERE id = 'w0'",
    )
    .await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_ne!(status(1).await.0, "queued");
    // A project path that cannot be resolved fails its action; it does not wait forever.
    let gone = base.join("gone").display().to_string();
    let (g, s) = (
        "77777777-7777-4777-8777-777777777774",
        "cccccccc-0000-4000-8000-000000000004",
    );
    sql(
        &pool,
        &format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, context) VALUES
               ('{s}', '{ALICE}', '{WS}', 'webchat', 'p4', 'chat', 'Project', '{{\"devMode\": true, \"projectPath\": \"{gone}\"}}');
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state, priority) VALUES ('{g}', '{ALICE}', '{WS}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active', 1);
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) VALUES ('{g}', '{s}', 'work', 'owner');
             INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message) VALUES ('{g}', gen_random_uuid(), '{s}', {BOTH});"
        ),
    )
    .await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    let (failed, why): (String, Option<String>) =
        sqlx::query_as("SELECT status, result FROM companion_actions WHERE session_id = $1::uuid")
            .bind(s)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(failed, "failed");
    assert!(why.unwrap().contains("does not exist"));
    pool.close().await;
    drop(pg);
}

/// `workspace.additionalPaths`: one folder.
async fn allow(pool: &PgPool, folder: &std::path::Path) {
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.additionalPaths', $1, 'json', 'workspace')")
        .bind(json!([folder]).to_string())
        .execute(pool)
        .await
        .unwrap();
}

/// What a user writes in the context of a session claims nothing outside the
/// folders of that user: it stops nobody else's work, and its own action
/// fails in the same way whether the path is there or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_project_path_outside_the_owners_folders_claims_nothing() {
    const BOB: &str = "22222222-2222-4222-8222-222222222222";
    const WS_B: &str = "aaaaaaaa-0000-4000-8000-0000000000bb";
    let (pg, _url, pool) = common::start_pg().await;
    let base = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(base.path()).unwrap();
    std::fs::create_dir_all(base.join("repo/.git")).unwrap();
    allow(&pool, &base).await;
    let secret = tempfile::tempdir().unwrap();
    let mut seed = format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
           ('{WS_B}', '{BOB}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision, options)
           VALUES ('{ALICE}', '{WS}', true, 'coordinate', 1, '{{\"maxConcurrent\": 10}}'),
                  ('{BOB}', '{WS_B}', true, 'coordinate', 1, '{{\"maxConcurrent\": 10}}');"
    );
    let there = secret.path().display().to_string();
    let missing = secret.path().join("missing").display().to_string();
    let repo = base.join("repo").display().to_string();
    // Bob's first session is at work; the others and Alice's are queued.
    for (n, (user, ws, path)) in [
        (BOB, WS_B, "/"),
        (BOB, WS_B, there.as_str()),
        (BOB, WS_B, missing.as_str()),
        (ALICE, WS, repo.as_str()),
    ]
    .into_iter()
    .enumerate()
    {
        use std::fmt::Write as _;
        let (g, s) = (
            format!("77777777-7777-4777-8777-77777777777{n}"),
            format!("cccccccc-0000-4000-8000-00000000000{n}"),
        );
        write!(
            seed,
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, context) VALUES
               ('{s}', '{user}', '{ws}', 'webchat', 'p{n}', 'chat', 'Project', '{{\"devMode\": true, \"projectPath\": \"{path}\"}}');
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state, priority) VALUES ('{g}', '{user}', '{ws}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active', 1);
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) VALUES ('{g}', '{s}', 'work', 'owner');"
        )
        .unwrap();
        if n == 0 {
            write!(
                seed,
                "INSERT INTO agents (id, session_id, user_id, status) VALUES ('w0', '{s}', '{user}', 'running');"
            )
        } else {
            write!(
                seed,
                "INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message) VALUES ('{g}', gen_random_uuid(), '{s}', {BOTH});"
            )
        }
        .unwrap();
    }
    sql(&pool, &seed).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    let done: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT status, result FROM companion_actions ORDER BY session_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let said = |n: usize, path: &str| {
        let (status, result) = &done[n];
        assert_eq!(status, "failed", "{done:?}");
        result.clone().unwrap().replace(path, "PATH")
    };
    assert_eq!(said(0, &there), said(1, &missing));
    assert_ne!(done[2].0, "queued", "{done:?}");
    let claims: Vec<String> = sqlx::query_scalar("SELECT resource FROM companion_claims")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(claims, [format!("checkout:{repo}")]);
    pool.close().await;
    drop(pg);
}

/// Checking who may start takes no second connection while the claim holds
/// one, and two chats in one checkout of an SSH environment take turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claims_need_one_connection_and_cover_remote_checkouts() {
    let (pg, url, pool) = common::start_pg().await;
    let base = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(base.path()).unwrap();
    std::fs::create_dir_all(base.join("repo/.git")).unwrap();
    allow(&pool, &base).await;
    let environments = json!([{"id": "box", "name": "Box", "userId": ALICE, "backend": "ssh", "enabled": true,
        "roots": ["/srv"], "ssh": {"host": "box.example", "user": "alice"}}]);
    let mut seed = format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision, options)
           VALUES ('{ALICE}', '{WS}', true, 'coordinate', 1, '{{\"maxConcurrent\": 10}}');
         INSERT INTO settings (key, value, value_type, category)
           VALUES ('security.executionEnvironments', '{environments}', 'json', 'test');"
    );
    let local = json!({"devMode": true, "projectPath": base.join("repo")});
    let remote =
        |path: &str| json!({"devMode": true, "projectPath": path, "executionEnvironmentId": "box"});
    for (n, context) in [
        local,
        remote("/srv/app"),
        remote("/srv/x/../app/web"),
        remote("/srv/other"),
    ]
    .iter()
    .enumerate()
    {
        use std::fmt::Write as _;
        let (g, s) = (
            format!("77777777-7777-4777-8777-77777777777{n}"),
            format!("cccccccc-0000-4000-8000-00000000000{n}"),
        );
        write!(
            seed,
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, context)
               VALUES ('{s}', '{ALICE}', '{WS}', 'webchat', 'p{n}', 'chat', 'Project', '{context}');
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state, priority) VALUES ('{g}', '{ALICE}', '{WS}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active', 3 - {n});
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) VALUES ('{g}', '{s}', 'work', 'owner');
             INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message) VALUES ('{g}', gen_random_uuid(), '{s}', {BOTH});"
        )
        .unwrap();
    }
    sql(&pool, &seed).await;
    let one = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(&url)
        .await
        .unwrap();
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        one.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    let mut claims: Vec<String> = sqlx::query_scalar("SELECT resource FROM companion_claims")
        .fetch_all(&pool)
        .await
        .unwrap();
    claims.sort();
    let here = format!("checkout:{}", base.join("repo").display());
    assert_eq!(
        claims,
        [
            here.as_str(),
            "remote:box:/srv/app",
            "remote:box:/srv/other"
        ]
    );
    let (status, why): (String, Option<String>) = sqlx::query_as(
        "SELECT status, result FROM companion_actions WHERE session_id = 'cccccccc-0000-4000-8000-000000000002'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "queued", "{why:?}");
    assert!(why.unwrap().starts_with("Waiting: another"));
    one.close().await;
    pool.close().await;
    drop(pg);
}
