//! Throwaway `pgvector/pgvector:pg18` containers for the octipus-db
//! integration tests (the image `contract/scripts/db.ts` dumps from),
//! labelled `octipus-rust-test=1` and removed with their volume on drop
//! or, when the test process dies without dropping, by [`Reaper`]; and the Node command line the tests run the reference implementation with.
#![allow(clippy::unwrap_used, clippy::expect_used, dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

mod node_reference;
mod reaper;
pub use node_reference::{in_node_reference, node_reference};
pub use reaper::Reaper;

pub const IMAGE: &str = "pgvector/pgvector:pg18";
pub const DB: &str = "octipus";
pub const PASSWORD: &str = "test-only";

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

pub fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(args)
        .output()
        .expect("docker must be installed for the octipus-db integration tests");
    assert!(
        out.status.success(),
        "docker {args:?} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

pub struct Pg {
    pub name: String,
    pub url: String,
    reaper: Option<Reaper>,
}

impl Pg {
    pub fn start() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "octipus-rust-db-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let reaper = Reaper::arm(&name);
        // The lane's own label too, so a lane's leftovers can be found and removed.
        let lane = std::env::var("OCTIPUS_LANE_ID")
            .ok()
            .filter(|l| !l.is_empty())
            .map(|l| format!("octipus.lane={l}"));
        let lane_args = lane.as_deref().map_or(Vec::new(), |l| vec!["--label", l]);
        docker(
            &[
                &[
                    "run",
                    "-d",
                    "--name",
                    &name,
                    "--label",
                    "octipus-rust-test=1",
                ][..],
                &lane_args,
                &[
                    "-e",
                    &format!("POSTGRES_PASSWORD={PASSWORD}"),
                    "-e",
                    &format!("POSTGRES_DB={DB}"),
                    "-p",
                    "127.0.0.1::5432",
                    IMAGE,
                ][..],
            ]
            .concat(),
        );
        // From here on, Drop removes the container even if startup fails.
        let mut pg = Self {
            name,
            url: String::new(),
            reaper: Some(reaper),
        };
        let port = docker(&["port", &pg.name, "5432/tcp"]);
        let port = port.lines().next().unwrap().rsplit(':').next().unwrap();
        pg.url = format!("postgres://postgres:{PASSWORD}@127.0.0.1:{port}/{DB}");
        // -h: the init script's temporary server listens on the socket only.
        let deadline = Instant::now() + Duration::from_mins(1);
        while !Command::new("docker")
            .args([
                "exec",
                &pg.name,
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-U",
                "postgres",
                "-d",
                DB,
            ])
            .output()
            .is_ok_and(|o| o.status.success())
        {
            assert!(Instant::now() < deadline, "Postgres not ready in 60 s");
            std::thread::sleep(Duration::from_millis(250));
        }
        pg
    }
}

impl Drop for Pg {
    fn drop(&mut self) {
        if let Some(reaper) = self.reaper.take() {
            reaper.remove();
        }
    }
}

/// The Node reference's `tsx` running `script` (a repository path is run from
/// the reference, [`in_node_reference`]) against `url` with the test-only
/// environment Node's config insists on (as contract/scripts/lib.ts).
pub fn node_command(url: &str, script: &Path) -> Command {
    let root = node_reference();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    cmd.arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(in_node_reference(script))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", std::env::var_os("HOME").unwrap_or_default())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("TZ", "UTC")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url)
        .env("LOG_LEVEL", "warn");
    cmd
}
