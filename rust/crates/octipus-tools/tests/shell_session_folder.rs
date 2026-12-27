//! Without a project the file tools write into the session folder; the shell
//! starts there too, and an approved command runs where it was approved.
//!
//! The approval test needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use octipus_tools::filesystem::Filesystem;
use octipus_tools::middleware::{Caller, dispatch};
use octipus_tools::permissions::Rules;
use octipus_tools::shell::sandbox::SandboxMode;
use octipus_tools::shell::tool::{Shell, ShellConfig, resolve_shell_cwd};
use octipus_tools::{ToolContext, ToolGroup, WorkspaceConfig, WorkspaceFs};
use serde_json::{Value, json};

const USER: &str = "11111111-1111-4111-8111-111111111111";
const SESSION: &str = "55555555-5555-4555-8555-555555555555";

fn config(root: &Path) -> WorkspaceConfig {
    WorkspaceConfig {
        root_path: root.to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    }
}

fn ctx() -> ToolContext {
    ToolContext {
        agent_id: "a1".into(),
        user_id: USER.into(),
        session_id: SESSION.into(),
        role: "general".into(),
        ..ToolContext::default()
    }
}

fn shell(workspace: WorkspaceConfig) -> Shell {
    Shell::new(ShellConfig {
        workspace,
        sandbox_mode: SandboxMode::Off,
        ssh_agent: false,
        cli_runtimes: Vec::new(),
        heavy: octipus_tools::heavy::HeavyLimits::default(),
    })
}

fn call(group: &dyn ToolGroup, name: &str, args: &Value, ctx: &ToolContext) -> Value {
    group.run(name, args.as_object().unwrap(), ctx).unwrap()
}

fn real(p: impl AsRef<Path>) -> String {
    let p = std::fs::canonicalize(p).unwrap();
    p.to_string_lossy().into_owned()
}

#[test]
fn the_shell_starts_where_the_file_tools_write() {
    let ws = tempfile::tempdir().unwrap();
    let c = config(ws.path());
    let (files, shell) = (Filesystem::new(c.clone()), shell(c.clone()));
    let root = WorkspaceFs::for_agent(&c, &ctx()).unwrap().root;
    let root = Path::new(&root);
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(root.join("app/Cargo.toml"), "").unwrap();
    std::fs::create_dir_all(root.join("plain")).unwrap();
    let cwd = |requested: Option<&str>, ctx: &ToolContext| {
        resolve_shell_cwd(requested.map(|r| json!(r)).as_ref(), ctx, &c)
    };

    // Nothing written yet: the workspace root, and no word about it.
    assert_eq!(cwd(None, &ctx()).unwrap(), real(root));
    let first = call(&shell, "run", &json!({ "command": "ls" }), &ctx());
    assert!(first.get("cwd").is_none(), "{first}");

    let wrote = json!({ "path": "pkg/calc.txt", "content": "42" });
    let wrote = call(&files, "write_file", &wrote, &ctx());
    let file = Path::new(wrote["path"].as_str().unwrap());
    let session = real(file.parent().unwrap().parent().unwrap());
    assert!(session.contains("/sessions/"), "{session}");

    let read = json!({ "command": "cat pkg/calc.txt" });
    let read = call(&shell, "run", &read, &ctx());
    assert_eq!(read["stdout"], json!("42"), "{read}");
    assert_eq!(real(read["cwd"].as_str().unwrap()), session);

    // A named folder: the session's own first, then the workspace's.
    assert_eq!(cwd(Some("pkg"), &ctx()).unwrap(), format!("{session}/pkg"));
    for there in ["app", "plain"] {
        assert_eq!(cwd(Some(there), &ctx()).unwrap(), real(root.join(there)));
    }
    let absolute = root.to_string_lossy();
    assert_eq!(cwd(Some(&absolute), &ctx()).unwrap(), real(root));
    assert!(cwd(Some("../../../../../../../.."), &ctx()).is_err());

    // A project, a pipeline stage and switched-off session folders keep theirs.
    let mut project = ctx();
    project.project_path = Some(real(root.join("app")));
    assert_eq!(cwd(None, &project).unwrap(), real(root.join("app")));
    let mut stage = ctx();
    stage.pipeline_id = Some("p1".into());
    assert_eq!(cwd(None, &stage).unwrap(), real(root));
    let off = WorkspaceConfig {
        session_folders: false,
        ..c.clone()
    };
    assert_eq!(resolve_shell_cwd(None, &ctx(), &off).unwrap(), real(root));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_command_runs_where_it_was_approved() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{USER}', 'u1', '{{}}');
         INSERT INTO sessions (id, user_id, channel_type, channel_id)
           VALUES ('{SESSION}', '{USER}', 'webchat', 'a');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let ws = tempfile::tempdir().unwrap();
    let c = config(ws.path());
    let root = WorkspaceFs::for_agent(&c, &ctx()).unwrap().root;
    let group: Arc<dyn ToolGroup> = Arc::new(shell(c.clone()));
    let caller = Caller {
        agent_id: "a1".into(),
        user_id: USER.into(),
        session_id: SESSION.into(),
        role: "general".into(),
        root: true,
        attended: Some(true),
        trigger: "user".into(),
        ..Caller::default()
    };
    let approve = async {
        for _ in 0..200 {
            let id: Option<String> = sqlx::query_scalar(
                "SELECT id::text FROM permission_requests WHERE status = 'pending'",
            )
            .fetch_optional(&db)
            .await
            .unwrap();
            if let Some(id) = id {
                // The run's first file arrives while the person decides.
                let wrote = json!({ "path": "a.txt", "content": "x" });
                call(&Filesystem::new(c.clone()), "write_file", &wrote, &ctx());
                sqlx::query(
                    "UPDATE permission_requests SET status = 'approved' WHERE id = $1::uuid",
                )
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the command never asked");
    };
    let args = json!({ "command": "rm -rf build" });
    std::fs::create_dir_all(Path::new(&root).join("build")).unwrap();
    let (rules, ctx) = (Rules::defaults(), ctx());
    let run = dispatch(
        &db,
        &rules,
        &group,
        "run",
        args.as_object().unwrap(),
        &caller,
        &ctx,
    );
    let (ran, ()) = tokio::join!(run, approve);
    let ran = ran.unwrap();
    assert_eq!(ran["exitCode"], json!(0), "{ran}");
    assert!(!Path::new(&root).join("build").exists(), "{ran}");
}
