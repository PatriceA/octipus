//! Shared harness of the cron interop tests: a throwaway migrated Postgres
//! (label `octipus-rust-test=1`) and the Node backend in its own process
//! group, both removed on drop.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sqlx::PgPool;

pub const PASSWORD: &str = "test-only";

pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

pub fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(args)
        .output()
        .expect("docker must be installed");
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

pub struct Pg(pub String);

impl Drop for Pg {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", &self.0])
            .output();
    }
}

pub async fn start_pg() -> (Pg, String, PgPool) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "octipus-rust-db-test-cron-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    docker(&[
        "run",
        "-d",
        "--name",
        &name,
        "--label",
        "octipus-rust-test=1",
        "-e",
        &format!("POSTGRES_PASSWORD={PASSWORD}"),
        "-e",
        "POSTGRES_DB=octipus",
        "-p",
        "127.0.0.1::5432",
        "pgvector/pgvector:pg16",
    ]);
    let pg = Pg(name);
    let port = docker(&["port", &pg.0, "5432/tcp"]);
    let port = port
        .lines()
        .next()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .to_owned();
    let url = format!("postgres://postgres:{PASSWORD}@127.0.0.1:{port}/octipus");
    let deadline = Instant::now() + Duration::from_mins(1);
    let pool = loop {
        let ready = Command::new("docker")
            .args([
                "exec",
                &pg.0,
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-U",
                "postgres",
                "-d",
                "octipus",
            ])
            .output()
            .is_ok_and(|o| o.status.success());
        if ready && let Ok(pool) = PgPool::connect(&url).await {
            break pool;
        }
        assert!(Instant::now() < deadline, "Postgres not ready in 60 s");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let migrations = octipus_db::read_migrations(&repo().join("src/db/migrations")).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    (pg, url, pool)
}

/// The Node backend (`src/index.ts`) in its own process group, with the
/// conformance runner's fixed environment; no model provider is reachable.
pub struct Node {
    pub child: Child,
    pub port: u16,
    pub log: PathBuf,
    _work: tempfile::TempDir,
}

impl Node {
    pub fn start(url: &str, workers: Option<&str>) -> Self {
        Self::start_with(url, workers, &[])
    }

    /// [`Node::start`] with extra environment variables.
    pub fn start_with(url: &str, workers: Option<&str>, extra: &[(&str, &str)]) -> Self {
        let work = tempfile::tempdir().unwrap();
        for d in ["home", "workspace", "data", "documents"] {
            std::fs::create_dir_all(work.path().join(d)).unwrap();
        }
        std::fs::write(work.path().join("empty.env"), "").unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let log = work.path().join("node.log");
        let out = std::fs::File::create(&log).unwrap();
        let root = repo();
        let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
        cmd.arg("--import")
            .arg(root.join("scripts/md-loader.mjs"))
            .arg(root.join("src/index.ts"))
            .current_dir(&root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("LANG", "C.UTF-8")
            .env("TZ", "UTC")
            .env("HOME", work.path().join("home"))
            .env("ENV_FILE", work.path().join("empty.env"))
            .env("NODE_ENV", "production")
            .env("LOG_LEVEL", "info")
            .env("STORAGE_MODE", "external")
            .env("DATABASE_URL", url)
            .env("API_HOST", "127.0.0.1")
            .env("API_PORT", port.to_string())
            .env("DATA_DIR", work.path().join("data"))
            .env("WORKSPACE_PATH", work.path().join("workspace"))
            .env("DOCUMENTS_PATH", work.path().join("documents"))
            .env(
                "MASTER_KEY",
                "test-only-master-key-0123456789abcdef0123456789abcdef",
            )
            .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
            .env(
                "SESSION_SECRET",
                "test-only-session-secret-0123456789abcdef",
            )
            // Port 9 (discard): nothing answers, so no local model is touched.
            .env("OLLAMA_URL", "http://127.0.0.1:9")
            .env("LITELLM_URL", "http://127.0.0.1:9/v1")
            .env("LITELLM_PROXY_URL", "http://127.0.0.1:9/v1")
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .process_group(0);
        if let Some(v) = workers {
            cmd.env("OCTIPUS_BACKGROUND_WORKERS", v);
        }
        cmd.envs(extra.iter().copied());
        let mut node = Self {
            child: cmd.spawn().unwrap(),
            port,
            log,
            _work: work,
        };
        let deadline = Instant::now() + Duration::from_mins(3);
        while node.get("/api/health/ready") != Some(200) {
            assert!(
                node.child.try_wait().unwrap().is_none(),
                "Node exited early:\n{}",
                node.log_text()
            );
            assert!(
                Instant::now() < deadline,
                "Node not ready in 180 s:\n{}",
                node.log_text()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        node
    }

    pub fn get(&self, path: &str) -> Option<u16> {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .ok()?;
        let mut head = [0u8; 12];
        s.read_exact(&mut head).ok()?;
        std::str::from_utf8(&head[9..12]).ok()?.parse().ok()
    }

    pub fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let group = format!("-{}", self.child.id());
        let _ = Command::new("kill").args(["-TERM", "--", &group]).output();
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = Command::new("kill").args(["-KILL", "--", &group]).output();
        let _ = self.child.wait();
    }
}

/// A Docker bridge on a public (not `isPrivateIP`) /24, so the host holds an
/// address both backends' SSRF guards let through: the gateway, here
/// `11.<b>.<octet>.1` (b from 222 up). No container joins it; removed on drop.
pub struct PublicNet {
    pub name: String,
    pub gateway: std::net::IpAddr,
}

impl PublicNet {
    /// A routable-looking `11.<b>.<octet>.0/24` bridge. Concurrent lane gates
    /// on one Docker host create the same per-test octets, so a pool overlap
    /// moves on to the next second octet instead of failing the test.
    pub fn create(octet: u8) -> Self {
        let name = format!("octipus-rust-test-net-{octet}-{}", std::process::id());
        let mut last = String::new();
        for b in 222..=254u8 {
            let gateway = format!("11.{b}.{octet}.1");
            let out = Command::new("docker")
                .args([
                    "network",
                    "create",
                    "--label",
                    "octipus-rust-test=1",
                    "--subnet",
                    &format!("11.{b}.{octet}.0/24"),
                    "--gateway",
                    &gateway,
                    &name,
                ])
                .output()
                .expect("docker must be installed");
            if out.status.success() {
                return Self {
                    name,
                    gateway: gateway.parse().unwrap(),
                };
            }
            last = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(last.contains("overlaps"), "docker network create: {last}");
        }
        panic!("no free 11.x.{octet}.0/24 subnet: {last}");
    }
}

impl Drop for PublicNet {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["network", "rm", &self.name])
            .output();
    }
}
