//! A personal session's own project folder (`context.projectPath` of a
//! dev-mode session, no execution environment): where its turns work, and
//! which folders are refused.
use super::*;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

#[path = "project_folder/attachments.rs"]
mod attachments;

const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const SPACE_CHAT: &str = "cccccccc-0000-4000-8000-0000000000ff";

/// The install's root, a folder configured as an additional path with one
/// repository in it, and a folder outside both.
pub(super) struct Folders {
    pub(super) root: tempfile::TempDir,
    pub(super) allowed: tempfile::TempDir,
    pub(super) outside: tempfile::TempDir,
}

impl Folders {
    pub(super) async fn new(pool: &PgPool, fake: &Fake) -> Self {
        let f = Self {
            root: tempfile::tempdir().unwrap(),
            allowed: tempfile::tempdir().unwrap(),
            outside: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(f.repo().join("listed-in-repo")).unwrap();
        std::fs::create_dir_all(f.files()).unwrap();
        seed(pool, fake, f.root.path()).await;
        setting(
            pool,
            "workspace.additionalPaths",
            &json!([real(f.allowed.path())]).to_string(),
            "json",
        )
        .await;
        f
    }
    pub(super) fn repo(&self) -> std::path::PathBuf {
        real(self.allowed.path()).join("repo")
    }
    pub(super) fn files(&self) -> std::path::PathBuf {
        real(self.root.path()).join(format!("users/{ALICE}/workspaces/default/files"))
    }
    /// Every file named `name` under the three folders.
    fn found(&self, name: &str) -> Vec<std::path::PathBuf> {
        [&self.root, &self.allowed, &self.outside]
            .iter()
            .flat_map(|d| walkdir(&real(d.path())))
            .filter(|p| p.ends_with(name))
            .collect()
    }
}

fn real(p: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(p).unwrap()
}

async fn select(pool: &PgPool, session: &str, folder: &Path) {
    sqlx::query("UPDATE sessions SET context = coalesce(context, '{}'::jsonb) || $2::jsonb WHERE id = $1::uuid")
        .bind(session)
        .bind(json!({"devMode": true, "projectPath": folder}).to_string())
        .execute(pool)
        .await
        .unwrap();
}

fn write(name: &str) -> Value {
    json!({"content": "", "tool_calls": [
        call("w", "filesystem__write_file", &json!({"path": name, "content": "x"})),
        call("s", "shell__run", &json!({"command": "pwd"})),
    ]})
}

/// A root turn on an API model: its relative write, its shell and its folder
/// listing follow the project, also one chosen after the conversation began.
/// Without a project they stay in the workspace files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_root_works_in_the_sessions_project_folder() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![
        write("plain.txt"),
        json!({"content": "done"}),
        write("made.txt"),
    ])
    .await;
    let f = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES
               ('{ALICE}', 'filesystem', 'write', 'ALLOW'), ('{ALICE}', 'shell', 'execute', 'ALLOW');"
        ),
    )
    .await;
    let app = router(state(&pool));
    let listing = |request: &Value| {
        let text = request["messages"].to_string();
        let at = text.find("WORKSPACE: Root is ").expect("a listing");
        text[at..].chars().take(400).collect::<String>()
    };

    let (status, body) = chat(&app, "write the file").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = fake.chats.lock().unwrap().clone();
    let results = tool_results(&first[1]);
    let plain = f.found("plain.txt");
    assert_eq!(plain.len(), 1, "{plain:?} {results:?}");
    assert!(plain[0].starts_with(f.files()), "{plain:?}");
    let root = f.files().to_string_lossy().into_owned();
    assert!(results["s"].contains(&root), "{results:?}");
    assert!(listing(&first[0]).starts_with(&format!("WORKSPACE: Root is {root}\\n")));

    select(&pool, CHAT, &f.repo()).await;
    let (status, body) = chat(&app, "write the file").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    let results = tool_results(&chats[first.len() + 1]);
    let repo = f.repo();
    assert_eq!(f.found("made.txt"), [repo.join("made.txt")], "{results:?}");
    let repo = repo.to_string_lossy().into_owned();
    assert!(results["s"].contains(&repo), "{results:?}");
    let listing = listing(&chats[first.len()]);
    assert!(
        listing.starts_with(&format!("WORKSPACE: Root is {repo}\\n"))
            && listing.contains("listed-in-repo/"),
        "{listing}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A folder outside the allowed ones, by `..` or by a link, a missing one and
/// a file: the turn answers why, no model is called, and the file view
/// refuses it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_project_folder_fails_the_turn_with_the_reason() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    std::fs::write(f.outside.path().join("secret.txt"), "s").unwrap();
    std::fs::write(f.repo().join("file.txt"), "x").unwrap();
    let link = f.files().join("link");
    std::os::unix::fs::symlink(f.outside.path(), &link).unwrap();
    let up = f
        .repo()
        .join("../..")
        .join(f.outside.path().file_name().unwrap());
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into(), "sessions".into()])
            .with_native(Native::new(pool.clone(), env())),
    );
    let app = router(Arc::clone(&state));
    let outside = "is outside this workspace's files and the additional workspace paths";
    for (folder, why) in [
        (f.outside.path().to_owned(), outside),
        (up, outside),
        (link, outside),
        (f.repo().join("gone"), "does not exist"),
        (f.repo().join("file.txt"), "is not a folder"),
    ] {
        select(&pool, CHAT, &folder).await;
        let (_, body) = chat(&app, "write the file").await;
        assert!(body.to_string().contains(why), "{folder:?}: {body}");
        // A call of a turn that was already running is refused as well.
        let run = executor(&state, turn()).await.unwrap();
        let call = run(
            "filesystem__write_file",
            json!({"path": "stray.txt", "content": "x"}),
        );
        let refused = call.unwrap().await.unwrap_err();
        assert!(refused.contains(why), "{folder:?}: {refused}");
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/sessions/{CHAT}/files?path=secret.txt"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{folder:?}: {body}");
        assert_eq!(body["code"], "project_folder");
        assert!(
            body["error"].as_str().is_some_and(|e| e.contains(why)),
            "{folder:?}: {body}"
        );
    }
    assert!(fake.chats.lock().unwrap().is_empty(), "no model was called");
    assert_eq!(f.found("stray.txt"), Vec::<std::path::PathBuf>::new());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A lane stage keeps its worktree whatever the session's project is, and a
/// shared space never reads one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lane_worktree_wins_and_a_space_ignores_the_project_folder() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let lane = tempfile::tempdir().unwrap();
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('{SPACE}', 'shared', 'Team', 'team', 'team');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'editor');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{SPACE_CHAT}', '{ALICE}', '{SPACE}', 'webchat', 's');"
        ),
    )
    .await;
    let state = state(&pool);
    let write = |turn: Turn, name: &'static str| {
        let state = Arc::clone(&state);
        async move {
            let run = executor(&state, turn).await.unwrap();
            run(
                "filesystem__write_file",
                json!({"path": name, "content": "x"}),
            )
            .unwrap()
            .await
        }
    };
    for project in [f.repo(), f.repo().join("gone")] {
        select(&pool, CHAT, &project).await;
        let _scope = octipus_api::turn_tools::stage_scope(
            "agent-1",
            "pipe-1",
            Some("item-1"),
            Some(&lane.path().to_string_lossy()),
            None,
        );
        let _ = std::fs::remove_file(lane.path().join("lane.txt"));
        write(turn(), "lane.txt").await.unwrap();
        assert!(lane.path().join("lane.txt").is_file());
        assert_eq!(f.found("lane.txt"), Vec::<std::path::PathBuf>::new());
    }

    select(&pool, SPACE_CHAT, &f.repo()).await;
    let in_space = Turn {
        session_id: SPACE_CHAT.into(),
        workspace_id: Some(SPACE.into()),
        ..turn()
    };
    let answer = write(in_space, "space.txt").await;
    let found = f.found("space.txt");
    assert_eq!(found.len(), 1, "{answer:?}");
    assert!(
        found[0].starts_with(real(f.root.path()).join(format!("spaces/{SPACE}/files"))),
        "{found:?}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A stand-in `claude` that writes `from-cli.txt` where it starts and notes
/// each start as one line: its folder, then its arguments.
pub(super) struct FakeClaude(tempfile::TempDir);

impl FakeClaude {
    pub(super) async fn new(pool: &PgPool) -> Self {
        let bin = tempfile::tempdir().unwrap();
        let claude = bin.path().join("claude");
        std::fs::write(
            &claude,
            r#"#!/bin/sh
read -r input
if [ "${input#/compact}" != "$input" ]; then
  echo "$(pwd -P) compact $3" >> "$0.log"
  echo "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"session_id\":\"$3\"}"
  echo '{"type":"result","is_error":false,"usage":{"input_tokens":1,"output_tokens":1}}'
  exit 0
fi
echo "$input" >> "$0.input"
echo made > from-cli.txt
echo "$(pwd -P) $*" | tr '\n' ' ' >> "$0.log"
echo >> "$0.log"
echo '{"type":"system","subtype":"init","session_id":"v","model":"claude-x"}'
echo '{"type":"result","subtype":"success","result":"cli done","session_id":"v","num_turns":1,"usage":{"input_tokens":1,"output_tokens":1}}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        setting(
            pool,
            "cliModels.claudeCode.binaryPath",
            &claude.to_string_lossy(),
            "string",
        )
        .await;
        Self(bin)
    }
    pub(super) fn started(&self) -> Vec<String> {
        self.read("claude.log").lines().map(str::to_owned).collect()
    }
    /// The messages every start was given.
    fn input(&self) -> String {
        self.read("claude.input")
    }
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.path().join(name)).unwrap_or_default()
    }
}

/// Select a host environment over `root` for the chat.
async fn environment(pool: &PgPool, root: &Path) {
    let environment = json!([{
        "id": "e", "name": "e", "userId": ALICE, "workspaceId": null, "backend": "host",
        "hostIdentity": true, "roots": [root], "enabled": true, "revision": 1,
    }]);
    setting(
        pool,
        "security.executionEnvironments",
        &environment.to_string(),
        "json",
    )
    .await;
    exec(
        pool,
        &format!(
            "UPDATE sessions SET context = '{{\"executionEnvironmentId\": \"e\"}}' WHERE id = '{CHAT}';"
        ),
    )
    .await;
}

/// A root on a vendor CLI starts in the project. Its vendor conversation
/// continues in the same folder and starts anew when the project changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cli_root_starts_in_the_sessions_project_folder() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let claude = FakeClaude::new(&pool).await;
    exec(
        &pool,
        "UPDATE model_config SET provider = 'cli', model_id = 'cli/claude', endpoint = NULL WHERE name = 'chat-model'",
    )
    .await;
    // `/compact` is served by the gateway's commands.
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into(), "gateway".into()])
            .with_native(Native::new(pool.clone(), env())),
    ));
    let started = || claude.started();
    let turn = async |message: &str| {
        let (status, body) = chat(&app, message).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.to_string().contains("cli done"), "{body}");
        started().last().cloned().expect("the CLI ran")
    };

    let plain = turn("one").await;
    assert!(
        plain.starts_with(&format!("{} ", f.files().display())),
        "{plain}"
    );
    assert_eq!(f.found("from-cli.txt"), [f.files().join("from-cli.txt")]);

    select(&pool, CHAT, &f.repo()).await;
    let first = turn("two").await;
    assert!(
        first.starts_with(&format!("{} ", f.repo().display())),
        "{first}"
    );
    assert!(f.repo().join("from-cli.txt").is_file());
    assert!(!first.contains("--resume"), "{first}");
    let again = turn("three").await;
    assert!(
        again.starts_with(&format!("{} ", f.repo().display())) && again.contains("--resume"),
        "{again}"
    );

    // The vendor files its conversation by folder: it is compacted there.
    let (status, body) = chat(&app, "/compact").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let compacted = started().last().cloned().unwrap();
    assert!(
        compacted.starts_with(&format!("{} compact ", f.repo().display())),
        "{compacted} {body}"
    );

    let runs = started().len();
    select(&pool, CHAT, f.outside.path()).await;
    let (_, body) = chat(&app, "four").await;
    assert!(body.to_string().contains("is outside"), "{body}");
    assert_eq!(started().len(), runs, "the CLI did not start");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// An additional path that is a link allows the projects in the folder it
/// leads to, by either spelling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_linked_additional_path_allows_its_projects() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let link = real(f.root.path()).join("projects");
    std::os::unix::fs::symlink(real(f.allowed.path()), &link).unwrap();
    setting(
        &pool,
        "workspace.additionalPaths",
        &json!([link]).to_string(),
        "json",
    )
    .await;
    let state = state(&pool);
    for (folder, name) in [(link.join("repo"), "a.txt"), (f.repo(), "b.txt")] {
        select(&pool, CHAT, &folder).await;
        let run = executor(&state, turn()).await.unwrap();
        run(
            "filesystem__write_file",
            json!({"path": name, "content": "x"}),
        )
        .unwrap()
        .await
        .unwrap();
        assert!(f.repo().join(name).is_file(), "{folder:?}");
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Git and the tools that take a path start in the project, or the lane's
/// worktree, and in the workspace files without one. Git refuses a folder
/// outside them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_and_path_tools_start_in_the_project_folder() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let lane = tempfile::tempdir().unwrap();
    let mark = |dir: &Path, name: &str| {
        let done = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(dir)
            .status()
            .unwrap();
        assert!(done.success());
        std::fs::write(dir.join("t.csv"), format!("{name}\n1\n")).unwrap();
        std::fs::write(dir.join(format!("{name}.txt")), "x").unwrap();
    };
    mark(&f.files(), "in_files");
    mark(&f.repo(), "in_repo");
    mark(lane.path(), "in_lane");
    mark(f.outside.path(), "in-outside");
    let state = state(&pool);
    let check = async |place: &str| {
        let run = executor(&state, turn()).await.unwrap();
        let ask = async |name: &str, args: Value| run(name, args).unwrap().await;
        for args in [json!({}), json!({"path": "."})] {
            let status = ask("git__status", args.clone()).await.unwrap();
            assert!(status.contains(&format!("{place}.txt")), "{args}: {status}");
        }
        let query = json!({"path": "t.csv"});
        let table = ask("data__csv_query", query).await.unwrap();
        assert!(table.contains(place), "{place}: {table}");
        let outside = ask("git__status", json!({"path": f.outside.path()})).await;
        let text = format!("{outside:?}");
        assert!(text.contains("outside the workspace"), "{text}");
    };
    check("in_files").await;
    select(&pool, CHAT, &f.repo()).await;
    check("in_repo").await;
    let _scope = octipus_api::turn_tools::stage_scope(
        "agent-1",
        "pipe-1",
        Some("item-1"),
        Some(&lane.path().to_string_lossy()),
        None,
    );
    check("in_lane").await;
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A child the root starts works in the session's project as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swarm_child_works_in_the_sessions_project_folder() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![
        json!({"when": "MARK-CHILD", "content": "", "tool_calls": [
            call("cw", "filesystem__write_file", &json!({"path": "child.txt", "content": "x"})),
        ]}),
        json!({"when": "DELEGATE", "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": "MARK-CHILD write it"})),
        ]}),
    ])
    .await;
    let f = Folders::new(&pool, &fake).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES
               ('{ALICE}', 'filesystem', 'write', 'ALLOW');"
        ),
    )
    .await;
    role_tools(&pool, "coding", &json!(["filesystem", "shell"])).await;
    select(&pool, CHAT, &f.repo()).await;
    let app = router(state(&pool));
    let (status, body) = chat(&app, "DELEGATE it").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(settled_child(&pool, "coding").await.0, "completed");
    let chats = fake.chats.lock().unwrap().clone();
    assert_eq!(
        f.found("child.txt"),
        [f.repo().join("child.txt")],
        "{chats:?}"
    );
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// With an execution environment its own folders place the project, so one
/// outside the additional paths works; one outside the environment does not,
/// though the additional paths allow it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_environment_places_the_project_folder_instead() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(vec![write("env.txt")]).await;
    let f = Folders::new(&pool, &fake).await;
    let granted = real(f.outside.path());
    std::fs::create_dir_all(granted.join("repo")).unwrap();
    environment(&pool, &granted).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO skill_permissions (user_id, skill_id, action, level) VALUES
               ('{ALICE}', 'filesystem', 'write', 'ALLOW'), ('{ALICE}', 'shell', 'execute', 'ALLOW');"
        ),
    )
    .await;
    let state = state(&pool);
    let app = router(Arc::clone(&state));
    select(&pool, CHAT, &granted.join("repo")).await;
    let (status, body) = chat(&app, "write the file").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chats = fake.chats.lock().unwrap().clone();
    assert_eq!(
        f.found("env.txt"),
        [granted.join("repo/env.txt")],
        "{chats:?}"
    );

    select(&pool, CHAT, &f.repo()).await;
    let run = executor(&state, turn()).await.unwrap();
    let refused = run("git__status", json!({})).unwrap().await;
    let text = format!("{refused:?}");
    assert!(text.contains("approved folders"), "{text}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// With an execution environment a vendor CLI starts in the project the
/// environment allows too, with that folder's listing and attached files,
/// and is compacted there. A link in the environment's folder does not make
/// what it leads to one of them, for the CLI, the tools or the file view.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cli_root_starts_in_its_environments_project() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let claude = FakeClaude::new(&pool).await;
    let granted = real(f.outside.path());
    let project = granted.join("repo");
    std::fs::create_dir_all(project.join("listed-in-environment")).unwrap();
    std::fs::write(project.join("notes.txt"), "attached-from-project").unwrap();
    std::fs::write(f.files().join("notes.txt"), "attached-from-files").unwrap();
    environment(&pool, &granted).await;
    exec(
        &pool,
        "UPDATE model_config SET provider = 'cli', model_id = 'cli/claude', endpoint = NULL WHERE name = 'chat-model'",
    )
    .await;
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(
                ["agents", "chat", "gateway", "sessions"]
                    .map(str::to_owned)
                    .to_vec(),
            )
            .with_native(Native::new(pool.clone(), env())),
    );
    let app = router(Arc::clone(&state));

    // An environment places the project without dev mode as well.
    for (context, message) in [
        (json!({"projectPath": project}), "one"),
        (json!({"projectPath": project, "devMode": true}), "two"),
    ] {
        sqlx::query("UPDATE sessions SET context = context || $2::jsonb WHERE id = $1::uuid")
            .bind(CHAT)
            .bind(context.to_string())
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = request(
            &app,
            "POST",
            "/api/chat",
            json!({"message": message, "sessionId": CHAT,
                   "fileRefs": [{"path": "notes.txt", "protectionLevel": 1}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.to_string().contains("cli done"), "{body}");
        let start = claude.started().last().cloned().unwrap();
        assert!(
            start.starts_with(&format!("{} ", project.display())),
            "{message}: {start}"
        );
        // A continued conversation is not given the listing again.
        let given = claude.started().join("\n") + &claude.input();
        assert!(given.contains("listed-in-environment"), "{given}");
        assert!(given.contains("attached-from-project"), "{given}");
        assert!(!given.contains("attached-from-files"), "{given}");
    }
    assert_eq!(f.found("from-cli.txt"), [project.join("from-cli.txt")]);
    let (status, body) = chat(&app, "/compact").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let compacted = claude.started().last().cloned().unwrap();
    assert!(
        compacted.starts_with(&format!("{} compact ", project.display())),
        "{compacted} {body}"
    );

    let runs = claude.started().len();
    std::fs::write(f.repo().join("secret.txt"), "s").unwrap();
    let link = granted.join("link");
    std::os::unix::fs::symlink(f.repo(), &link).unwrap();
    select(&pool, CHAT, &link).await;
    let (_, body) = chat(&app, "three").await;
    assert!(body.to_string().contains("approved folders"), "{body}");
    assert_eq!(claude.started().len(), runs, "the CLI did not start");
    let run = executor(&state, turn()).await.unwrap();
    for path in ["secret.txt".into(), f.repo().join("secret.txt")] {
        let path: std::path::PathBuf = path;
        let read = run("filesystem__read_file", json!({"path": path}));
        let refused = read.unwrap().await;
        assert!(refused.is_err(), "{path:?}: {refused:?}");
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/sessions/{CHAT}/files?path={}", path.display()),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{path:?}: {body}");
    }
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Whether this process has a worktrees folder of its own. If not, `name`
/// runs again in one that has: the folder is read from the environment.
fn with_own_worktrees(name: &str) -> bool {
    const SET: &str = "OCTIPUS_WORKTREES_DIR";
    const RUN: &str = "OCTIPUS_TEST_OWN_WORKTREES";
    if std::env::var_os(RUN).is_some() {
        return true;
    }
    let dir = tempfile::tempdir().unwrap();
    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(SET, real(dir.path()))
        .env(RUN, "1")
        .status()
        .unwrap();
    assert!(run.success(), "{name} failed");
    false
}

/// A coding child on a vendor CLI gets a worktree of the session's project,
/// but none of a project whose repository lies outside the allowed folders.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_childs_worktree_is_made_of_a_repository_in_the_allowed_folders() {
    if !with_own_worktrees(&common::test_name(
        module_path!(),
        "a_childs_worktree_is_made_of_a_repository_in_the_allowed_folders",
    )) {
        return;
    }
    let (pg, _url, pool) = common::start_pg().await;
    let delegate = |when: &str| {
        json!({"when": when, "content": "", "tool_calls": [
            call("sp", "spawn_child", &json!({"role": "coding", "taskBrief": format!("Work on {when}")})),
        ]})
    };
    let fake = Fake::start(vec![delegate("DELEGATE-ONE"), delegate("DELEGATE-TWO")]).await;
    let f = Folders::new(&pool, &fake).await;
    let claude = FakeClaude::new(&pool).await;
    setting(&pool, "swarm.worktreeIsolation", "true", "boolean").await;
    exec(
        &pool,
        "UPDATE model_config SET topics = ARRAY['everyday', 'verify', 'research'],
                topic_roles = topic_roles - 'build' WHERE name = 'chat-model';
         INSERT INTO model_config (name, provider, model_id, is_enabled, supports_tools, topics, topic_roles)
         VALUES ('cli-model', 'cli', 'cli/claude', true, true, ARRAY['build'], '{\"build\": \"primary\"}');",
    )
    .await;
    role_tools(&pool, "coding", &json!(["filesystem", "shell"])).await;
    let repository = |dir: &Path| {
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "c",
            ],
        ] {
            let done = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap();
            assert!(done.success());
        }
    };
    repository(&f.repo());
    let app = router(state(&pool));
    let child = async |message: &str| {
        exec(
            &pool,
            "DELETE FROM agents WHERE parent_agent_id IS NOT NULL",
        )
        .await;
        let before = claude.started().len();
        let (status, body) = chat(&app, message).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        settled_child(&pool, "coding").await;
        let started = claude.started();
        assert!(started.len() > before, "{body}");
        started[before].split(' ').next().unwrap().to_owned()
    };
    let worktrees = std::env::var("OCTIPUS_WORKTREES_DIR").unwrap();
    select(&pool, CHAT, &f.repo()).await;
    let own = child("DELEGATE-ONE").await;
    assert!(own.starts_with(&worktrees), "{own}");

    let (elsewhere, pointer) = (
        real(f.outside.path()),
        f.repo().parent().unwrap().join("pointer"),
    );
    repository(&elsewhere);
    std::fs::create_dir(&pointer).unwrap();
    std::fs::write(
        pointer.join(".git"),
        format!("gitdir: {}\n", elsewhere.join(".git").display()),
    )
    .unwrap();
    select(&pool, CHAT, &pointer).await;
    assert_eq!(child("DELEGATE-TWO").await, pointer.to_string_lossy());
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// Media the app made in a project chat stays in the workspace files: the
/// file view shows it, but does not change it or show what lies beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_project_chat_shows_the_media_kept_in_the_workspace_files() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    ));
    let media = f.files().join(".octipus/media");
    std::fs::create_dir_all(media.join("generated")).unwrap();
    let (made, beside) = (media.join("generated/a.txt"), f.files().join("beside.txt"));
    std::fs::write(&made, "made").unwrap();
    std::fs::write(&beside, "beside").unwrap();
    select(&pool, CHAT, &f.repo()).await;
    let read = async |file: &Path| {
        let uri = format!("/api/sessions/{CHAT}/files?path={}", file.display());
        request(&app, "GET", &uri, Value::Null).await
    };
    let (status, body) = read(&made).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "made");
    assert_ne!(read(&beside).await.0, StatusCode::OK);
    let (status, body) = request(
        &app,
        "PUT",
        &format!("/api/sessions/{CHAT}/files"),
        json!({"path": made, "content": "changed"}),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(std::fs::read_to_string(&made).unwrap(), "made");

    // A link in its place shows nothing.
    std::fs::rename(&media, f.files().join("moved")).unwrap();
    std::fs::write(f.outside.path().join("secret.txt"), "s").unwrap();
    std::os::unix::fs::symlink(f.outside.path(), &media).unwrap();
    let (status, body) = read(&media.join("secret.txt")).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// The file view reaches a Companion goal's attachments in the session the
/// goal created, and in no other: a session's own context grants nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one goal: its session, then contexts that claim the same
async fn only_a_goals_own_session_reaches_its_attachments() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    ));
    let (brief, beside) = (f.files().join("brief.md"), f.files().join("beside.md"));
    let secret = real(f.outside.path()).join("secret.txt");
    for file in [&brief, &beside, &secret] {
        std::fs::write(file, "original").unwrap();
    }
    let read = async |session: &str, file: &Path| {
        let uri = format!("/api/sessions/{session}/files?path={}", file.display());
        request(&app, "GET", &uri, Value::Null).await
    };
    let put = async |session: &str, file: &Path, content: &str| {
        let uri = format!("/api/sessions/{session}/files");
        request(&app, "PUT", &uri, json!({"path": file, "content": content})).await
    };

    let (status, goal) = request(
        &app,
        "POST",
        "/api/companion/goals",
        json!({
            "requestKey": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "title": "t", "request": "r",
            "outcome": "o", "acceptanceCriteria": ["c"],
            "attachments": [{"path": brief, "protectionLevel": 1}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{goal}");
    let uri = format!("/api/companion/goals/{}", goal["id"].as_str().unwrap());
    let (status, goal) = request(
        &app,
        "PUT",
        &format!("{uri}/authorization"),
        json!({"expectedRevision": goal["revision"], "profile": {"executionScope": "run", "repoPath": f.repo()}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{goal}");
    let (status, started) = request(
        &app,
        "POST",
        &format!("{uri}/sessions"),
        json!({
            "requestKey": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            "expectedRevision": goal["revision"], "projectPath": f.repo()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let own = started["sessionId"].as_str().unwrap();
    let (status, body) = read(own, &brief).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "original");
    let (status, body) = request(
        &app,
        "PUT",
        &format!("/api/sessions/{own}/files"),
        json!({"path": brief, "content": "edited", "baseVersion": body["version"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(std::fs::read_to_string(&brief).unwrap(), "edited");
    let (status, body) = read(own, &beside).await;
    assert_ne!(status, StatusCode::OK, "{body}");

    // The same claims in contexts the user writes, on create and on change.
    for path in [Path::new("/"), f.outside.path(), &secret] {
        let context = json!({"companion": {"goalId": goal["id"], "sourceFiles": [{"path": path}]}});
        let (status, created) = request(
            &app,
            "POST",
            "/api/sessions",
            json!({"channelType": "webchat", "channelId": "c", "context": context}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        for id in [CHAT, own] {
            let (status, body) = request(
                &app,
                "PATCH",
                &format!("/api/sessions/{id}"),
                json!({"context": context}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        for id in [created["id"].as_str().unwrap(), CHAT, own] {
            let (status, body) = read(id, &secret).await;
            assert_ne!(status, StatusCode::OK, "{path:?}: {body}");
            for file in [secret.clone(), real(f.outside.path()).join("new.txt")] {
                let (status, body) = put(id, &file, "changed").await;
                assert_ne!(status, StatusCode::OK, "{path:?}: {body}");
            }
        }
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "original");
        assert!(!f.outside.path().join("new.txt").exists());
    }

    // What is stored counts only while its owner may use the folder.
    select(&pool, own, &f.repo()).await;
    let extra = real(f.allowed.path()).join("extra.txt");
    std::fs::write(&extra, "extra").unwrap();
    sqlx::query("UPDATE companion_goals SET attachments = $1::jsonb")
        .bind(json!([{"path": brief}, {"path": secret}, {"path": extra}]).to_string())
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = read(own, &secret).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    let (status, body) = put(own, &secret, "changed").await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(read(own, &extra).await.0, StatusCode::OK);
    setting(
        &pool,
        "workspace.additionalPaths",
        &json!([f.repo()]).to_string(),
        "json",
    )
    .await;
    // A server that has read the change.
    let changed = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env())),
    ));
    let uri = |file: &Path| format!("/api/sessions/{own}/files?path={}", file.display());
    let (status, body) = request(&changed, "GET", &uri(&extra), Value::Null).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    let (status, body) = request(&changed, "GET", &uri(&brief), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The attachment is that file, not whatever its path leads to later.
    assert_eq!(read(own, &brief).await.0, StatusCode::OK);
    std::fs::remove_file(&brief).unwrap();
    std::os::unix::fs::symlink(&secret, &brief).unwrap();
    let (status, body) = read(own, &brief).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    drop(fake);
    pool.close().await;
    drop(pg);
}
