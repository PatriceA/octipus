//! Exercise the shipped executable, real TCP listener and Unix signal handling.
#![cfg(unix)]
// Test-only helpers outside #[test] fns panic on setup failure by design.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        // Always reap our own child, including after a failed assertion.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_octipus"));
    cmd.env_clear().env("NODE_ENV", "test");
    cmd
}

#[test]
fn cli_reports_all_invalid_fields() {
    let result = command()
        .args(["serve"])
        .env("API_PORT", "0")
        .env("DB_POOL_SIZE", "101")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8(result.stderr).unwrap();
    for field in ["API_PORT", "DB_POOL_SIZE"] {
        assert!(stderr.contains(field), "{stderr}");
    }
}

#[test]
fn migrate_requires_database_url() {
    let result = command().arg("migrate").output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.contains("DATABASE_URL"), "{stderr}");

    // Journal problems are reported before any connection is attempted
    // (port 1 would refuse it).
    let result = command()
        .args([
            "migrate",
            "--migrations-dir",
            "/nonexistent-octipus-migrations",
        ])
        .env("DATABASE_URL", "postgres://u:test-only-pw@127.0.0.1:1/db")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.contains("_journal.json"), "{stderr}");
    assert!(!stderr.contains("test-only-pw"), "{stderr}");

    // SKIP_MIGRATIONS=true succeeds without touching the database, like Node.
    let result = command()
        .arg("migrate")
        .env("DATABASE_URL", "postgres://u:p@127.0.0.1:1/db")
        .env("SKIP_MIGRATIONS", "true")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(0));
}

#[test]
fn migrate_skip_requires_the_exact_true_value_and_bypasses_file_loading() {
    let work = tempfile::tempdir().unwrap();
    for skip in ["", "false", "TRUE", "1", "true"] {
        let result = command()
            .args([
                "migrate",
                "--migrations-dir",
                "missing directory with spaces",
            ])
            .current_dir(work.path())
            .env("DATABASE_URL", "postgres://u:p@127.0.0.1:1/db")
            .env("SKIP_MIGRATIONS", skip)
            .output()
            .unwrap();
        let stderr = String::from_utf8(result.stderr).unwrap();
        let stdout = String::from_utf8(result.stdout).unwrap();
        if skip == "true" {
            assert_eq!(result.status.code(), Some(0), "{stderr}");
            assert!(stdout.contains("Skipping migrations"), "{stdout}");
        } else {
            assert_eq!(result.status.code(), Some(1), "{skip}: {stderr}");
            assert!(stderr.contains("_journal.json"), "{skip}: {stderr}");
            assert!(!stdout.contains("Skipping migrations"), "{skip}: {stdout}");
        }
    }
}

#[test]
fn migrate_resolves_default_and_custom_directories_from_the_process_cwd() {
    let work = tempfile::tempdir().unwrap();
    for path in [octipus_db::MIGRATIONS_DIR, "custom migrations with spaces"] {
        let dir = work.path().join(path);
        std::fs::create_dir_all(dir.join("meta")).unwrap();
        std::fs::write(
            dir.join("meta/_journal.json"),
            r#"{"entries":[{"tag":"missing_sql","when":1}]}"#,
        )
        .unwrap();
        let mut cmd = command();
        cmd.arg("migrate");
        if path != octipus_db::MIGRATIONS_DIR {
            cmd.args(["--migrations-dir", path]);
        }
        let result = cmd
            .current_dir(work.path())
            .env("DATABASE_URL", "postgres://u:p@127.0.0.1:1/db")
            .output()
            .unwrap();
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert_eq!(result.status.code(), Some(1), "{stderr}");
        // Finding the journal but not its SQL proves the selected directory
        // was used, before any database connection is attempted.
        assert!(stderr.contains("missing_sql.sql"), "{path}: {stderr}");
    }
}

/// `start_server` retries when the child loses the bind race; that relies on
/// serve failing loud and never logging readiness when the port is taken.
#[test]
fn serve_fails_loud_without_listening_when_port_is_taken() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let result = command()
        .arg("serve")
        .env("API_HOST", "127.0.0.1")
        .env("API_PORT", taken.local_addr().unwrap().port().to_string())
        .env("LOG_FORMAT", "json")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let stdout = String::from_utf8(result.stdout).unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(!stdout.contains("octipus front listening"), "{stdout}");
    assert!(stderr.contains("cannot listen on 127.0.0.1:"), "{stderr}");
}

#[test]
fn serve_rejects_a_web_dist_dir_that_is_not_a_directory() {
    let work = tempfile::tempdir().unwrap();
    let file = work.path().join("index.html");
    std::fs::write(&file, "x").unwrap();
    for dir in [file, work.path().join("missing")] {
        let result = command()
            .arg("serve")
            // Rejected before binding, so the default port is never touched.
            .env("WEB_DIST_DIR", &dir)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(
            stderr.contains("WEB_DIST_DIR") && stderr.contains("is not a directory"),
            "{stderr}"
        );
    }
}

#[test]
fn serve_takes_the_cron_topic_only_when_told_and_able() {
    for (owner, message) in [
        ("node", "OCTIPUS_CRON_OWNER must be rust or off"),
        ("rust", "OCTIPUS_CRON_OWNER=rust needs DATABASE_URL"),
    ] {
        let result = command()
            .arg("serve")
            // Rejected before binding, so the default port is never touched.
            .env("OCTIPUS_CRON_OWNER", owner)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.contains(message), "{stderr}");
    }
}

/// Starts `octipus serve` on a free loopback port and returns once it has
/// logged that it listens, together with a channel of its stdout lines.
///
/// A port freed for the child can be taken by another process (for example a
/// docker-proxy from a concurrently running `PostgreSQL` test) before the child
/// binds it. Connecting by polling would then reach that foreign listener, so
/// readiness comes from the child's own log line, and a lost bind race (the
/// child exits before listening) is retried on a new port.
fn start_server() -> (Server, SocketAddr, Receiver<String>) {
    for _ in 0..5 {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut server = Server(
            command()
                .arg("serve")
                .env("API_HOST", "127.0.0.1")
                .env("API_PORT", addr.port().to_string())
                .env("LOG_FORMAT", "json")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let stdout = server.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut early = Vec::new();
        // Times out after 15 s; EOF (child exited, e.g. port taken) retries.
        while let Ok(line) = rx.recv_timeout(Duration::from_secs(15)) {
            let listening = line.contains("octipus front listening");
            early.push(line);
            if listening {
                let (replay, logs) = mpsc::channel();
                for line in early.into_iter().chain(rx.try_iter()) {
                    replay.send(line).unwrap();
                }
                // Forward the rest so callers see one complete log stream.
                thread::spawn(move || {
                    for line in rx {
                        if replay.send(line).is_err() {
                            break;
                        }
                    }
                });
                return (server, addr, logs);
            }
        }
        // Dropping `server` reaps the child before the next attempt.
        eprintln!("server did not listen, retrying: {early:?}");
    }
    panic!("server could not bind a free port in five attempts");
}

#[test]
fn serve_exposes_health_and_drains_on_sigterm_and_sigint() {
    for signal in ["-TERM", "-INT"] {
        let (mut server, addr, logs) = start_server();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        drop(stream);

        let mut health = TcpStream::connect(addr).unwrap();
        health
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        health
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        health.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with(r#"{"status":"ok"}"#), "{response}");
        assert!(
            Command::new("kill")
                .args([signal, &server.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        loop {
            if let Some(status) = server.0.try_wait().unwrap() {
                assert!(status.success(), "shutdown: {status}");
                break;
            }
            assert!(Instant::now() < deadline, "server did not terminate");
            thread::sleep(Duration::from_millis(10));
        }
        // The reader thread ends at stdout EOF, i.e. once the child exited.
        let logs: String = logs.iter().map(|line| line + "\n").collect();
        for line in logs.lines() {
            let _: serde_json::Value = serde_json::from_str(line).unwrap();
        }
        assert!(
            logs.contains("shutdown signal received, draining connections"),
            "{logs}"
        );
        assert!(logs.contains("shut down"), "{logs}");
    }
}

#[test]
fn cli_shell_guard_denies_without_configuration() {
    let mut child = command()
        .arg("cli-shell-guard")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"tool_input":{"command":"wget https://x.io"}}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""permissionDecision":"deny""#),
        "{stdout}"
    );
}

fn run_shell_guard(raw: &[u8]) -> std::process::Output {
    let work = tempfile::tempdir().unwrap();
    let mut child = command()
        .arg("cli-shell-guard")
        .current_dir(work.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(raw).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn cli_shell_guard_preserves_both_vendor_wire_formats() {
    // Node-recorded outputs pin bytes, field names and absence of log noise.
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../crates/octipus-tools/tests/fixtures/cli-shell-guard.json"
    ))
    .unwrap();
    for (raw, index) in [
        (
            r#"{"tool_input":{"command":"wget https://example.com"}}"#,
            0,
        ),
        (
            r#"{"toolCall":{"args":{"CommandLine":"wget https://example.com"}}}"#,
            2,
        ),
    ] {
        let out = run_shell_guard(raw.as_bytes());
        assert_eq!(out.status.code(), Some(0));
        assert!(out.stderr.is_empty(), "{:?}", out.stderr);
        assert_eq!(
            out.stdout,
            fixture["hook"][index].as_str().unwrap().as_bytes()
        );
    }
}

#[test]
fn cli_shell_guard_allows_public_reads_and_fails_open_on_invalid_input() {
    for raw in [
        "",
        "{",
        "null",
        "[]",
        "{}",
        r#"{"tool_input":null}"#,
        r#"{"tool_input":{"command":42}}"#,
        r#"{"toolCall":{"args":{"CommandLine":false}}}"#,
        r#"{"tool_input":{"command":"curl -I https://example.com"}}"#,
        r#"{"tool_input":{"command":"curl -s https://example.com"}}"#,
        r#"{"tool_input":{"command":"wget x # octipus-fallback: no registered tool"}}"#,
        r#"{"tool_input":{"command":"printf 'Grüße 🦀'"}}"#,
    ] {
        let out = run_shell_guard(raw.as_bytes());
        assert_eq!(out.status.code(), Some(0), "{raw}");
        assert!(out.stdout.is_empty(), "{raw}: {:?}", out.stdout);
        assert!(out.stderr.is_empty(), "{raw}: {:?}", out.stderr);
    }
    // read_to_string rejects invalid UTF-8 before parsing; match Node's
    // fail-open contract without printing partial JSON or diagnostics.
    let out = run_shell_guard(&[0xff]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

#[test]
fn cli_shell_guard_hook_command_runs_from_a_path_with_spaces() {
    let work = tempfile::tempdir().unwrap();
    let exe = work.path().join("octipus hook binary");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_octipus"), &exe).unwrap();
    let hook = octipus_tools::cli_agent::shell_guard::hook_command(&exe);
    let mut child = Command::new("/bin/sh")
        .args(["-c", &hook])
        .env_clear()
        .current_dir(work.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"tool_input":{"command":"wget x"}}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty(), "{:?}", out.stderr);
    let response: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(response["hookSpecificOutput"]["permissionDecision"], "deny");
}

/// Known issue #92: with the limit at 2, three vendor agents that start a
/// build at once run at most two at a time, each through its own hook, and a
/// slot is free again once its build has ended.
#[test]
fn builds_of_three_vendor_agents_run_two_at_a_time_issue92() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let make = dir.path().join("make");
    std::fs::write(
        &make,
        "#!/bin/sh\necho start >> \"$BUILD_LOG\"\nsleep 1\necho end >> \"$BUILD_LOG\"\nexit 3\n",
    )
    .unwrap();
    std::fs::set_permissions(&make, std::fs::Permissions::from_mode(0o755)).unwrap();
    let log = dir.path().join("log");
    let limits = octipus_tools::heavy::HeavyLimits {
        max: 2,
        dir: dir.path().join("slots"),
        ..Default::default()
    }
    .to_env();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let run = |program: &str, args: &[&str], stdin: &str| {
        let mut child = Command::new(program)
            .args(args)
            .env(octipus_tools::heavy::HEAVY_ENV, &limits)
            .env("BUILD_LOG", &log)
            .env("PATH", &path)
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                let call = serde_json::json!({ "tool_name": "Bash",
                    "permission_mode": "bypassPermissions", "cwd": dir.path(),
                    "tool_input": { "command": "make" } });
                let hook = run(
                    env!("CARGO_BIN_EXE_octipus"),
                    &["cli-shell-guard"],
                    &call.to_string(),
                );
                let answer: serde_json::Value = serde_json::from_slice(&hook.stdout).unwrap();
                let command = answer["hookSpecificOutput"]["updatedInput"]["command"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let built = run("sh", &["-c", &command], "");
                assert_eq!(built.status.code(), Some(3), "the command's own exit code");
                assert!(built.stderr.is_empty(), "{:?}", built.stderr);
            });
        }
    });
    let (mut now, mut peak, mut ended) = (0, 0, 0);
    for line in std::fs::read_to_string(&log).unwrap().lines() {
        if line == "start" {
            now += 1;
            peak = std::cmp::max(peak, now);
        } else {
            now -= 1;
            ended += 1;
        }
    }
    assert_eq!((peak, ended), (2, 3));
}
