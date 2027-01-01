//! The shipped server, run as a program.
#![allow(dead_code)]

pub mod gateway;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use octipus_security::tokens::session_cache_key;
use serde_json::json;
use sqlx::PgPool;

/// Killed when it is dropped, also by a failed test.
pub struct Server {
    process: Child,
    pub base: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Server {
    /// `octipus serve` on the database `url`, with its files and its log
    /// (`server.log`, of this start) in `work`.
    pub async fn start(url: &str, work: &Path, env: &[(&str, &str)]) -> Self {
        let log = work.join("server.log");
        // Another program may take the port first.
        for _ in 0..5 {
            let mut server = Self::spawn("serve", url, work, env);
            let end = Instant::now() + Duration::from_mins(1);
            while Instant::now() < end && server.process.try_wait().unwrap().is_none() {
                let text = std::fs::read_to_string(&log).unwrap();
                if text.contains("octipus front listening") {
                    return server;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        panic!("{}", std::fs::read_to_string(&log).unwrap());
    }

    /// `octipus <command>`, without waiting for it.
    pub fn spawn(command: &str, url: &str, work: &Path, env: &[(&str, &str)]) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let out = std::fs::File::create(work.join("server.log")).unwrap();
        Self {
            process: Command::new(env!("CARGO_BIN_EXE_octipus"))
                .env_clear()
                .current_dir(work)
                .arg(command)
                .env("PATH", system_path())
                .env("HOME", work)
                .env("NODE_ENV", "test")
                .env("LOG_FORMAT", "json")
                .env("STORAGE_MODE", "external")
                .env("DATABASE_URL", url)
                .env("DATA_DIR", work.join("data"))
                .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
                .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
                .env("SESSION_SECRET", "test-only-session-secret-0123456789")
                .env("API_HOST", "127.0.0.1")
                .env("API_PORT", port.to_string())
                .env("API_RATE_LIMIT_PER_MINUTE", "0")
                .env("RATE_LIMIT_MAX", "0")
                .envs(env.iter().copied())
                .stdin(Stdio::null())
                .stdout(out.try_clone().unwrap())
                .stderr(out)
                .spawn()
                .unwrap(),
            base: format!("http://127.0.0.1:{port}"),
        }
    }

    pub fn id(&self) -> u32 {
        self.process.id()
    }

    /// Whether it ended well.
    pub fn finish(mut self) -> bool {
        self.process.wait().unwrap().success()
    }

    /// As a crash or the kernel does it: nothing is finished or cleaned up.
    pub fn kill(mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

/// `PATH` without what a developer installed in their home directory: the
/// server would find and start their Codex or Claude.
fn system_path() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap();
    let home = std::env::home_dir().unwrap();
    std::env::join_paths(std::env::split_paths(&path).filter(|dir| !dir.starts_with(&home)))
        .unwrap()
}

/// `name` is this user's session token from now on.
pub async fn sign_in(db: &PgPool, name: &str, id: &str, admin: bool) {
    let now = chrono::Utc::now();
    let iso =
        |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({"userId": id, "username": name, "isAdmin": admin, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now)});
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')
         ON CONFLICT (key) DO UPDATE SET value = $2, expires_at = now() + interval '1 day'",
    )
    .bind(session_cache_key(name))
    .bind(value.to_string())
    .execute(db)
    .await
    .unwrap();
}
