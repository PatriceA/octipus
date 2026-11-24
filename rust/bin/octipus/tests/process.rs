//! Exercise the shipped executable, real TCP listener and Unix signal handling.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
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
fn cli_reports_missing_upstream_and_all_invalid_fields() {
    let result = command()
        .args(["serve"])
        .env("API_PORT", "0")
        .env("DB_POOL_SIZE", "101")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8(result.stderr).unwrap();
    for field in ["API_PORT", "DB_POOL_SIZE", "OCTIPUS_UPSTREAM_URL"] {
        assert!(stderr.contains(field), "{stderr}");
    }
}

#[test]
fn migrate_requires_database_url_but_not_upstream() {
    let result = command().arg("migrate").output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.contains("DATABASE_URL"), "{stderr}");
    assert!(!stderr.contains("OCTIPUS_UPSTREAM_URL"), "{stderr}");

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
fn serve_exposes_health_and_drains_on_sigterm_and_sigint() {
    for signal in ["-TERM", "-INT"] {
        let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = reservation.local_addr().unwrap();
        // Hold an unserved upstream socket: metrics requests must never probe it.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        drop(reservation);
        let child = command()
            .arg("serve")
            .env("API_HOST", "127.0.0.1")
            .env("API_PORT", addr.port().to_string())
            .env(
                "OCTIPUS_UPSTREAM_URL",
                format!("http://{}", upstream.local_addr().unwrap()),
            )
            .env("LOG_FORMAT", "json")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Server(child);
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut stream = loop {
            if let Ok(stream) = TcpStream::connect(addr) {
                break stream;
            }
            assert!(
                server.0.try_wait().unwrap().is_none(),
                "server exited before listening"
            );
            assert!(Instant::now() < deadline, "server did not listen");
            thread::sleep(Duration::from_millis(10));
        };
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

        // Start a health request, then signal. Graceful shutdown must let the
        // in-flight two-second probe finish before the process exits.
        let mut health = TcpStream::connect(addr).unwrap();
        health
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        health
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        // Accept confirms the health handler has begun probing upstream.
        upstream.set_nonblocking(true).unwrap();
        let accepted = loop {
            match upstream.accept() {
                Ok((socket, _)) => break socket,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "health probe never connected");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("upstream accept: {err}"),
            }
        };
        assert!(
            Command::new("kill")
                .args([signal, &server.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let mut response = String::new();
        health.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("\"upstream\":\"down\""), "{response}");
        drop(accepted);
        loop {
            if let Some(status) = server.0.try_wait().unwrap() {
                assert!(status.success(), "shutdown: {status}");
                break;
            }
            assert!(Instant::now() < deadline, "server did not terminate");
            thread::sleep(Duration::from_millis(10));
        }
        let mut logs = String::new();
        server
            .0
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut logs)
            .unwrap();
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
