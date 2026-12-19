//! Shared harness of the cron interop tests: a throwaway migrated Postgres
//! (label `octipus-rust-test=1`) and the Node backend in its own process
//! group, both removed on drop (the container also by [`Reaper`] when the
//! test process dies without dropping).
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sqlx::PgPool;

#[path = "../../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
#[path = "../../../octipus-db/tests/common/reaper.rs"]
mod reaper;
#[allow(unused_imports)]
pub use node_reference::{in_node_reference, node_reference};
use reaper::Reaper;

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

pub struct Pg(pub String, Option<Reaper>);

impl Drop for Pg {
    fn drop(&mut self) {
        if let Some(reaper) = self.1.take() {
            reaper.remove();
        }
    }
}

pub async fn start_pg() -> (Pg, String, PgPool) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "octipus-rust-db-test-cron-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let reaper = Reaper::arm(&name);
    let lane = std::env::var("OCTIPUS_LANE_ID").map_or_else(
        |_| "octipus-rust-test=1".to_owned(),
        |lane| format!("octipus.lane={lane}"),
    );
    docker(&[
        "run",
        "-d",
        "--name",
        &name,
        "--label",
        "octipus-rust-test=1",
        "--label",
        &lane,
        "-e",
        &format!("POSTGRES_PASSWORD={PASSWORD}"),
        "-e",
        "POSTGRES_DB=octipus",
        "-p",
        "127.0.0.1::5432",
        "pgvector/pgvector:pg18",
    ]);
    let pg = Pg(name, Some(reaper));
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
    // Three minutes: a full gate beside other lanes' gates (load average
    // above 100) has kept a fresh container from answering for over 60 s.
    let deadline = Instant::now() + Duration::from_mins(3);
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
        assert!(Instant::now() < deadline, "Postgres not ready in 180 s");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let migrations = octipus_db::read_migrations(&repo().join(octipus_db::MIGRATIONS_DIR)).unwrap();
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
    /// Kills the group and removes `_work` if the test dies without `Drop`.
    reaper: Option<Reaper>,
}

impl Node {
    pub fn start(url: &str, workers: Option<&str>) -> Self {
        Self::start_with(url, workers, &[])
    }

    /// [`Node::start`] with extra environment variables.
    ///
    /// The port is picked free and released before Node binds it, so another
    /// process can take it in between (1f52a043). Only that collision, Node
    /// exiting with `EADDRINUSE` on its own port, restarts on a fresh port;
    /// any other early exit fails the test with Node's log.
    pub fn start_with(url: &str, workers: Option<&str>, extra: &[(&str, &str)]) -> Self {
        for _ in 0..3 {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            match Self::spawn_on(port, url, workers, extra) {
                Ok(node) => return node,
                Err(log) => eprintln!("Node lost its port to another process, restarting:\n{log}"),
            }
        }
        panic!("Node lost its listen port three times in a row");
    }

    /// One start on `port`; `Err(log)` only when Node exited on `EADDRINUSE`
    /// for that port.
    pub fn spawn_on(
        port: u16,
        url: &str,
        workers: Option<&str>,
        extra: &[(&str, &str)],
    ) -> Result<Self, String> {
        let work = tempfile::tempdir().unwrap();
        for d in ["home", "workspace", "data", "documents"] {
            std::fs::create_dir_all(work.path().join(d)).unwrap();
        }
        std::fs::write(work.path().join("empty.env"), "").unwrap();
        let log = work.path().join("node.log");
        let out = std::fs::File::create(&log).unwrap();
        let root = node_reference();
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
        let child = cmd.spawn().unwrap();
        let reaper = Some(Reaper::arm_process_group(child.id(), work.path()));
        let mut node = Self {
            child,
            port,
            log,
            _work: work,
            reaper,
        };
        let deadline = Instant::now() + Duration::from_mins(3);
        // Probe only once Node says it listens: until then the port may
        // belong to another test's server, which a probe would pollute
        // (a fake Graph server logged this harness's /api/health/ready).
        while !node.log_text().contains("API server started")
            || node.get("/api/health/ready") != Some(200)
        {
            if node.child.try_wait().unwrap().is_some() {
                let log = node.log_text();
                assert!(
                    log.contains(&format!(
                        "EADDRINUSE: address already in use 127.0.0.1:{port}"
                    )),
                    "Node exited early:\n{log}"
                );
                return Err(log);
            }
            assert!(
                Instant::now() < deadline,
                "Node not ready in 180 s:\n{}",
                node.log_text()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok(node)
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
        if let Some(reaper) = self.reaper.take() {
            reaper.disarm();
        }
    }
}

/// A Docker bridge on a public (not `isPrivateIP`) /24, so the host holds an
/// address both backends' SSRF guards let through: the gateway, here
/// `11.222.<octet>.1`. No container joins it; removed on drop.
pub struct PublicNet {
    pub name: String,
    pub gateway: std::net::IpAddr,
    reaper: Option<Reaper>,
}

impl PublicNet {
    /// Takes `11.222.<octet>.0/24`, or the next free /24 after it: the same
    /// tests run at once in other lanes' worktrees, and Docker refuses an
    /// overlapping pool.
    pub fn create(octet: u8) -> Self {
        let first = octet;
        for octet in (first..=u8::MAX).chain(0..first) {
            // `first` keeps names unique when two tests fall back to one octet.
            let name = format!(
                "octipus-rust-test-net-{first}-{octet}-{}",
                std::process::id()
            );
            let gateway = format!("11.222.{octet}.1");
            let reaper = Reaper::arm_network(&name);
            let mut create = Command::new("docker");
            create.args(["network", "create", "--label", "octipus-rust-test=1"]);
            if let Ok(lane) = std::env::var("OCTIPUS_LANE_ID") {
                create.args(["--label", &format!("octipus.lane={lane}")]);
            }
            let out = create
                .args(["--subnet", &format!("11.222.{octet}.0/24")])
                .args(["--gateway", &gateway, &name])
                .output()
                .expect("docker must be installed");
            let err = String::from_utf8_lossy(&out.stderr);
            if out.status.success() {
                return Self {
                    name,
                    gateway: gateway.parse().unwrap(),
                    reaper: Some(reaper),
                };
            }
            reaper.disarm();
            assert!(err.contains("overlaps"), "docker network create: {err}");
        }
        panic!("no free 11.222.x.0/24 for a test network");
    }
}

impl Drop for PublicNet {
    fn drop(&mut self) {
        let removed = Command::new("docker")
            .args(["network", "rm", &self.name])
            .output()
            .is_ok_and(|o| o.status.success());
        if let Some(reaper) = self.reaper.take() {
            // Failed removal: the reaper retries it, as for a container.
            if removed {
                reaper.disarm();
            } else {
                let _ = reaper.fire();
            }
        }
    }
}
