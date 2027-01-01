//! Shared harness of the database tests: a throwaway migrated Postgres
//! (label `octipus-rust-test=1`), removed on drop, and by [`Reaper`] when the
//! test process dies without dropping.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sqlx::PgPool;

#[path = "../../../octipus-db/tests/common/reaper.rs"]
mod reaper;
pub use reaper::Reaper;
#[path = "../../../octipus-db/tests/common/shared.rs"]
mod shared;
use shared::SharedDb;

pub const PASSWORD: &str = "test-only";

pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// The libtest name of test `name` in `module` (its `module_path!()`), for a
/// test that runs itself again in a child with `--exact`: a bare name matches
/// no test in the one `it` binary, and a child that runs none passes.
pub fn test_name(module: &str, name: &str) -> String {
    let (_, module) = module
        .split_once("::")
        .unwrap_or_else(|| panic!("{module} is not a module of the `it` test binary"));
    format!("{module}::{name}")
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

/// The container's name (empty for a database on the shared server).
pub struct Pg(pub String, Option<Reaper>, Option<SharedDb>);

impl Drop for Pg {
    fn drop(&mut self) {
        if let Some(reaper) = self.1.take() {
            reaper.remove();
        }
    }
}

/// A migrated database on the run's shared server; [`SharedDb`] says who may
/// not use it and takes [`start_pg_on`].
pub async fn start_pg() -> (Pg, String, PgPool) {
    let Some(db) = SharedDb::create() else {
        return start_pg_on("").await;
    };
    let url = db.url.clone();
    let pool = PgPool::connect(&url).await.unwrap();
    (Pg(String::new(), None, Some(db)), url, pool)
}

/// In a container of its own, on this port of the host (`""`: any), which it
/// keeps when it restarts.
pub async fn start_pg_on(port: &str) -> (Pg, String, PgPool) {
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
        &format!("127.0.0.1:{port}:5432"),
        "pgvector/pgvector:pg18-trixie",
    ]);
    let pg = Pg(name, Some(reaper), None);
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
        if Instant::now() > deadline {
            let state = "{{.State.Status}} {{.State.ExitCode}} {{.State.Error}}";
            let state = docker(&["inspect", "-f", state, &pg.0]);
            let log = Command::new("docker")
                .args(["logs", "--tail", "40", &pg.0])
                .output()
                .unwrap();
            panic!(
                "Postgres not ready in 180 s, answers itself: {ready}, container: {state}{}{}",
                String::from_utf8_lossy(&log.stdout),
                String::from_utf8_lossy(&log.stderr)
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let migrations = octipus_db::read_migrations(&repo().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    (pg, url, pool)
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
