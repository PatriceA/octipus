//! What a session's agents start and open: its background commands can be
//! stopped with it, and a pull request it opens is linked to it.
//!
//! The pull request test needs Docker.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use octipus_tools::middleware::{Caller, dispatch};
use octipus_tools::permissions::Rules;
use octipus_tools::session_processes::{self, StopOutcome};
use octipus_tools::shell::sandbox::SandboxMode;
use octipus_tools::shell::tool::{Shell, ShellConfig};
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

fn ctx(session: &str) -> ToolContext {
    ToolContext {
        agent_id: "a1".into(),
        user_id: USER.into(),
        session_id: session.into(),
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

fn alive(pid: u32) -> bool {
    let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    rustix::process::test_kill_process(pid).is_ok()
}

#[test]
fn settling_stops_only_what_its_session_started() {
    let ws = tempfile::tempdir().unwrap();
    let shell = shell(config(ws.path()));
    let start = |session: &str| {
        let args = json!({ "command": "sleep 60" });
        let out = shell
            .run("run_background", args.as_object().unwrap(), &ctx(session))
            .unwrap();
        u32::try_from(out["pid"].as_u64().unwrap()).unwrap()
    };
    let (mine, other) = (start("stop-mine"), start("stop-other"));
    assert!(alive(mine) && alive(other));

    let stopped = session_processes::stop("stop-mine");
    let seen: Vec<_> = stopped
        .iter()
        .map(|s| (s.pid, s.command.as_str(), s.outcome))
        .collect();
    assert_eq!(seen, [(mine, "sleep 60", StopOutcome::Stopped)]);
    assert!(!alive(mine), "the session's command still runs");
    assert!(alive(other), "another session's command was stopped");
    // Nothing is left to stop, and a session without commands stops none.
    assert!(session_processes::stop("stop-mine").is_empty());
    assert!(session_processes::stop("").is_empty());
    assert_eq!(session_processes::stop("stop-other").len(), 1);
    assert!(!alive(other));
}

/// A child that ignores the request to end does not outlive its command.
#[test]
fn a_stopped_commands_stubborn_child_goes_with_it() {
    let ws = tempfile::tempdir().unwrap();
    let c = config(ws.path());
    let at = ctx("stop-stubborn");
    let root = WorkspaceFs::for_agent(&c, &at).unwrap().root;
    std::fs::create_dir_all(&root).unwrap();
    let pid_file = Path::new(&root).join("child.pid");
    std::fs::write(
        Path::new(&root).join("serve.sh"),
        format!(
            "(trap '' TERM; exec sleep 60) &\necho $! > '{}'\nwait\n",
            pid_file.display()
        ),
    )
    .unwrap();
    let args = json!({ "command": format!("sh '{root}/serve.sh'") });
    shell(c)
        .run("run_background", args.as_object().unwrap(), &at)
        .unwrap();
    let child: u32 = (0..250)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
        })
        .unwrap();
    assert!(alive(child));
    assert_eq!(session_processes::stop("stop-stubborn").len(), 1);
    // Killed; whoever inherited it has a moment to take it up.
    let ended = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        !running(child)
    });
    assert!(ended, "the child still runs");
}

/// Running, as opposed to gone or only waiting to be taken up.
fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or_else(
        |_| alive(pid) && !cfg!(target_os = "linux"),
        |stat| {
            !stat
                .rsplit(')')
                .next()
                .unwrap_or_default()
                .trim_start()
                .starts_with('Z')
        },
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_an_agent_opens_is_linked_to_its_session() {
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
    let root = WorkspaceFs::for_agent(&c, &ctx(SESSION)).unwrap().root;
    std::fs::create_dir_all(&root).unwrap();
    // A `gh` that only prints what the real one does.
    let gh = Path::new(&root).join("gh");
    std::fs::write(&gh, "#!/bin/sh\necho https://github.com/o/r/pull/41\n").unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let group: Arc<dyn ToolGroup> = Arc::new(shell(c));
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
    // Whatever the rules ask about is approved.
    let approving = tokio::spawn({
        let db = db.clone();
        async move {
            loop {
                sqlx::query(
                    "UPDATE permission_requests SET status = 'approved' WHERE status = 'pending'",
                )
                .execute(&db)
                .await
                .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    });
    let run = async |command: &str| -> Value {
        let args = json!({ "command": command, "useShell": true });
        dispatch(
            &db,
            &Rules::defaults(),
            &group,
            "run",
            args.as_object().unwrap(),
            &caller,
            &ctx(SESSION),
        )
        .await
        .unwrap()
    };
    let linked = async || -> Vec<(String, i32, String, String)> {
        sqlx::query_as("SELECT repo, number, source, state FROM session_pull_requests")
            .fetch_all(&db)
            .await
            .unwrap()
    };

    let looked = run(&format!("PATH='{root}':$PATH; gh pr view 41")).await;
    assert_eq!(looked["exitCode"], json!(0), "{looked}");
    assert!(linked().await.is_empty(), "reading is not opening");

    let opened = run(&format!("PATH='{root}':$PATH; gh pr create --fill")).await;
    assert_eq!(opened["exitCode"], json!(0), "{opened}");
    let row = ("o/r".to_owned(), 41, "agent".to_owned(), "open".to_owned());
    assert_eq!(linked().await, std::slice::from_ref(&row));
    // Opened again (or printed again): still one link.
    run(&format!("PATH='{root}':$PATH; gh pr create --fill")).await;
    assert_eq!(linked().await, [row]);
    approving.abort();
}
