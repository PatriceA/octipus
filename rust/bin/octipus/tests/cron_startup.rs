//! Exercise cron ownership through the shipped binary and a disposable database.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../crates/octipus-api/tests/common/mod.rs"]
mod common;

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(url: &str, work: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_octipus"));
    cmd.env_clear()
        .current_dir(work)
        .arg("serve")
        .env("NODE_ENV", "test")
        .env("DATABASE_URL", url)
        .env("OCTIPUS_UPSTREAM_URL", "http://127.0.0.1:1")
        .env("OCTIPUS_CRON_OWNER", "rust")
        .env("API_HOST", "127.0.0.1")
        // The refusal must precede binding; no listener should ever open.
        .env("API_PORT", "1")
        .stdin(Stdio::null());
    cmd
}

async fn wait_for_exit(server: &mut Server) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "cron startup failed to terminate"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_enabled_schedule_refuses_startup_without_claiming_any_hook() {
    let (_pg, url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username, is_active) VALUES ('00000000-0000-4000-8000-000000004701', 'cron-startup', true)")
        .execute(&db).await.unwrap();
    // An unsupported future hook must block startup too. The native due hook
    // must remain untouched: checking only due hooks would lose future work.
    sqlx::query(
        "INSERT INTO hooks (id, user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         VALUES
         ('00000000-0000-4000-8000-000000004702', '00000000-0000-4000-8000-000000004701', 'future agent', 'schedule', '{\"cronExpression\":\"0 0 * * *\"}', 'spawn_agent', '{}', true, now() + interval '1 day'),
         ('00000000-0000-4000-8000-000000004703', '00000000-0000-4000-8000-000000004701', 'due native', 'schedule', '{\"scheduledAt\":\"2020-01-01T00:00:00Z\"}', 'webhook', '{}', true, now() - interval '1 minute')",
    ).execute(&db).await.unwrap();
    let before: Vec<String> =
        sqlx::query_scalar("SELECT row_to_json(hooks)::text FROM hooks ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    let work = tempfile::tempdir().unwrap();
    let err_path = work.path().join("stderr");
    let out_path = work.path().join("stdout");
    let mut cmd = command(&url, work.path());
    cmd.stdout(std::fs::File::create(&out_path).unwrap())
        .stderr(std::fs::File::create(&err_path).unwrap());
    let mut server = Server(cmd.spawn().unwrap());
    assert_eq!(wait_for_exit(&mut server).await.code(), Some(1));
    let stderr = std::fs::read_to_string(err_path).unwrap();
    let stdout = std::fs::read_to_string(out_path).unwrap();
    assert!(stderr.contains("1 enabled schedule hook(s)"), "{stderr}");
    assert!(
        stderr.contains("00000000-0000-4000-8000-000000004702 (spawn_agent)"),
        "{stderr}"
    );
    assert!(!stdout.contains("Starting cron loop"), "{stdout}");
    assert!(!stdout.contains("octipus front listening"), "{stdout}");
    let after: Vec<String> =
        sqlx::query_scalar("SELECT row_to_json(hooks)::text FROM hooks ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(before, after, "refused startup must leave hooks unchanged");
    let executions: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_executions")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(executions, 0);
    let notifications: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(notifications, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_bind_leaves_due_native_hook_unclaimed() {
    let (_pg, url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username, is_active) VALUES ('00000000-0000-4000-8000-000000004711', 'cron-bind', true)")
        .execute(&db).await.unwrap();
    // Passes the preflight, so only the bind failure stops the server. A cron
    // loop started before the bind would disable and execute this one-shot.
    sqlx::query(
        "INSERT INTO hooks (id, user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         VALUES ('00000000-0000-4000-8000-000000004712', '00000000-0000-4000-8000-000000004711', 'due native', 'schedule', '{\"scheduledAt\":\"2020-01-01T00:00:00Z\"}', 'webhook', '{}', true, now() - interval '1 minute')",
    ).execute(&db).await.unwrap();
    let before: Vec<String> =
        sqlx::query_scalar("SELECT row_to_json(hooks)::text FROM hooks ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    // Hold the port so the server's bind fails with EADDRINUSE.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let work = tempfile::tempdir().unwrap();
    let err_path = work.path().join("stderr");
    let out_path = work.path().join("stdout");
    let mut cmd = command(&url, work.path());
    cmd.env("API_PORT", port)
        .stdout(std::fs::File::create(&out_path).unwrap())
        .stderr(std::fs::File::create(&err_path).unwrap());
    let mut server = Server(cmd.spawn().unwrap());
    assert_eq!(wait_for_exit(&mut server).await.code(), Some(1));
    drop(taken);
    let stderr = std::fs::read_to_string(err_path).unwrap();
    assert!(stderr.contains("cannot listen on 127.0.0.1:"), "{stderr}");
    // Logged synchronously when the loop is spawned: deterministic proof the
    // loop never started, whereas the row checks below depend on timing.
    let stdout = std::fs::read_to_string(out_path).unwrap();
    assert!(
        !stdout.contains("this process runs the schedule hooks"),
        "{stdout}"
    );
    let after: Vec<String> =
        sqlx::query_scalar("SELECT row_to_json(hooks)::text FROM hooks ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(before, after, "failed bind must leave hooks unchanged");
    let executions: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_executions")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(executions, 0);
    let notifications: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(notifications, 0);
}
