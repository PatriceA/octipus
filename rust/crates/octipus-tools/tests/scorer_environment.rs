//! The scorer host in an execution environment (C1bc-rest, 013bf28a),
//! against src/core/swarm/scorers.ts:
//!
//! - SSH: `file_exists` asks the remote account (`remoteFilesystemOperation
//!   ('file_info')`, a miss reads "Remote file could not be verified: …",
//!   not retryable); `command_exit_zero` runs over the SSH transport in
//!   the environment's first root under its policy (background
//!   `automatic` approves `shell.execute`); `files_touched` diffs two
//!   remote snapshots (`snapshotWorkspace(root, { context })`).
//! - Host: the command runs in the environment's root; a policy that does
//!   not approve background work leaves it refused.
//!
//! A fake `ssh` first on PATH runs the remote payload (Node's
//! `REMOTE_COMMAND_PROGRAM` / `REMOTE_FILESYSTEM_PROGRAM` under `node -e`)
//! on this machine, so the test re-runs itself as a child with that PATH.
//! Needs Docker and `node`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use octipus_agent::swarm::ScorerHost;
use octipus_tools::environment::{Backend, ExecutionEnvironment, SshTarget};
use octipus_tools::middleware::{Caller, EnvironmentPolicy};
use octipus_tools::permissions::Rules;
use octipus_tools::scorers::{ScorerScope, ScorerSettings, ToolScorerHost};
use octipus_tools::shell::ShellConfig;
use octipus_tools::shell::sandbox::SandboxMode;
use octipus_tools::{ToolContext, WorkspaceConfig};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const CHILD: &str = "OCTIPUS_SCORER_ENV_CHILD";

const FAKE_SSH: &str = r#"#!/usr/bin/env python3
import subprocess, sys
data = sys.stdin.read()
sys.exit(subprocess.run(["sh", "-c", sys.argv[-1]], input=data, text=True).returncode)
"#;

fn host(db: &PgPool, backend: Backend, root: &Path, background: &str) -> ToolScorerHost {
    let settings = ScorerSettings {
        shell: ShellConfig {
            workspace: WorkspaceConfig {
                root_path: root.to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
        },
        flow_guard: true,
    };
    let policy = EnvironmentPolicy {
        id: "e1".into(),
        revision: "1".into(),
        background: background.into(),
        ssh: backend == Backend::Ssh,
        ..EnvironmentPolicy::default()
    };
    let environment = ExecutionEnvironment {
        id: "e1".into(),
        user_id: U1.into(),
        backend,
        roots: vec![root.to_string_lossy().into_owned()],
        ssh: (backend == Backend::Ssh).then(|| SshTarget {
            host: "remote.test".into(),
            user: "me".into(),
            port: 22,
        }),
        ..ExecutionEnvironment::default()
    };
    let scope = ScorerScope {
        caller: Caller {
            agent_id: "scorer-gate".into(),
            user_id: U1.into(),
            attended: Some(false),
            trigger: "user".into(),
            environment: Some(policy),
            ..Caller::default()
        },
        ctx: ToolContext {
            user_id: U1.into(),
            environment: Some(environment),
            ..ToolContext::default()
        },
        can_run_commands: true,
        tree_root: Some(root.to_string_lossy().into_owned()),
        ..ScorerScope::default()
    };
    ToolScorerHost::new(
        db.clone(),
        Rules::defaults(),
        settings,
        scope,
        Arc::new(AtomicBool::new(false)),
    )
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_mins(1)
}

async fn child(url: &str, world: &Path) {
    let db = PgPool::connect(url).await.unwrap();
    let root = world.join("root");

    // ── SSH ──
    let ssh = host(&db, Backend::Ssh, &root, "automatic");
    assert_eq!(ssh.file_exists("marker.txt").await, None);
    let miss = ssh.file_exists("missing.txt").await.unwrap();
    assert_eq!(miss.scorer, "file_exists");
    assert!(
        miss.reason
            .starts_with("Remote file could not be verified: ENOENT"),
        "{miss:?}"
    );
    assert_eq!(miss.retryable, Some(false));
    let outside = ssh.file_exists("/etc/hostname").await.unwrap();
    assert_eq!(
        outside.reason,
        "Remote file could not be verified: Path is outside approved remote folders"
    );
    assert_eq!(
        ssh.command("test -f marker.txt", None, deadline())
            .await
            .unwrap(),
        None
    );
    let failed = ssh
        .command("test -f missing.txt", None, deadline())
        .await
        .unwrap()
        .unwrap();
    assert!(failed.reason.starts_with("exited 1"), "{failed:?}");
    // The SSH round trip runs off the async worker: on a one-thread
    // runtime another task keeps ticking while `file_exists` waits.
    let (db2, root2) = (db.clone(), root.clone());
    let ticks = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let probe = host(&db2, Backend::Ssh, &root2, "automatic");
            let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = Arc::clone(&ticks);
            let ticker = tokio::spawn(async move {
                loop {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            });
            assert_eq!(probe.file_exists("marker.txt").await, None);
            ticker.abort();
            ticks.load(std::sync::atomic::Ordering::SeqCst)
        })
    })
    .join()
    .unwrap();
    assert!(ticks > 1, "the async worker was blocked ({ticks} ticks)");
    ssh.baseline().await;
    std::fs::write(root.join("new.txt"), "n").unwrap();
    assert_eq!(ssh.files_touched().await, Some(1));

    // ── Host ──
    let local = host(&db, Backend::Host, &root, "automatic");
    assert_eq!(
        local
            .command("test -f marker.txt", None, deadline())
            .await
            .unwrap(),
        None
    );
    // `background: ask` without a session: nobody can approve the command.
    let asking = host(&db, Backend::Host, &root, "ask");
    let refused = asking
        .command("test -f marker.txt", None, deadline())
        .await
        .unwrap()
        .unwrap();
    assert!(
        refused.reason.starts_with("refused: shell.execute is ASK"),
        "{refused:?}"
    );
    assert_eq!(refused.retryable, Some(false));
}

#[tokio::test(flavor = "multi_thread")]
async fn scorer_checks_run_in_ssh_and_host_environments() {
    if let (Ok(url), Ok(world)) = (
        std::env::var(CHILD),
        std::env::var("OCTIPUS_SCORER_ENV_WORLD"),
    ) {
        child(&url, Path::new(&world)).await;
        return;
    }
    let (_pg, url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let dir = tempfile::Builder::new()
        .prefix("scorer-env-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let world = std::fs::canonicalize(dir.path()).unwrap();
    for sub in ["bin", "root"] {
        std::fs::create_dir_all(world.join(sub)).unwrap();
    }
    std::fs::write(world.join("root/marker.txt"), "m").unwrap();
    std::fs::write(world.join("bin/ssh"), FAKE_SSH).unwrap();
    std::fs::set_permissions(
        world.join("bin/ssh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![world.join("bin")];
    paths.extend(std::env::split_paths(&path));
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "scorer_checks_run_in_ssh_and_host_environments",
            "--nocapture",
        ])
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env(CHILD, &url)
        .env("OCTIPUS_SCORER_ENV_WORLD", &world)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
