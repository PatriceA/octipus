//! A personal session's own project folder (`context.projectPath` of a
//! dev-mode session, no execution environment): where its turns work, and
//! which folders are refused.
use super::*;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const SPACE_CHAT: &str = "cccccccc-0000-4000-8000-0000000000ff";

/// The install's root, a folder configured as an additional path with one
/// repository in it, and a folder outside both.
struct Folders {
    root: tempfile::TempDir,
    allowed: tempfile::TempDir,
    outside: tempfile::TempDir,
}

impl Folders {
    async fn new(pool: &PgPool, fake: &Fake) -> Self {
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
    fn repo(&self) -> std::path::PathBuf {
        real(self.allowed.path()).join("repo")
    }
    fn files(&self) -> std::path::PathBuf {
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
        assert_ne!(status, StatusCode::OK, "{folder:?}: {body}");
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

/// A root on a vendor CLI starts in the project. Its vendor conversation
/// continues in the same folder and starts anew when the project changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cli_root_starts_in_the_sessions_project_folder() {
    let (pg, _url, pool) = common::start_pg().await;
    let fake = Fake::start(Vec::new()).await;
    let f = Folders::new(&pool, &fake).await;
    let bin = tempfile::tempdir().unwrap();
    let claude = bin.path().join("claude");
    std::fs::write(
        &claude,
        r#"#!/bin/sh
read -r _input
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
        &pool,
        "cliModels.claudeCode.binaryPath",
        &claude.to_string_lossy(),
        "string",
    )
    .await;
    exec(
        &pool,
        "UPDATE model_config SET provider = 'cli', model_id = 'cli/claude', endpoint = NULL WHERE name = 'chat-model'",
    )
    .await;
    let app = router(state(&pool));
    let started = || {
        std::fs::read_to_string(bin.path().join("claude.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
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

    let runs = started().len();
    select(&pool, CHAT, f.outside.path()).await;
    let (_, body) = chat(&app, "four").await;
    assert!(body.to_string().contains("is outside"), "{body}");
    assert_eq!(started().len(), runs, "the CLI did not start");
    drop(fake);
    pool.close().await;
    drop(pg);
}
