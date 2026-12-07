//! `STORAGE_MODE=embedded` (plan item 4g, decision D1): the bundled Postgres
//! starts without network access, and `octipus import-pglite` moves a Node
//! embedded-mode (PGlite) directory over without losing data.
#![cfg(unix)]
// Test-only helpers outside #[test] fns panic on setup failure by design.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn octipus(data_dir: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_octipus"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("ENV_FILE", "/dev/null")
        .env("STORAGE_MODE", "embedded")
        .env("DATA_DIR", data_dir)
        .env("LOG_FORMAT", "json")
        .current_dir(repo());
    cmd
}

fn ok(out: &Output) -> String {
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{}:\n{all}", out.status);
    all
}

/// The `applied` count the `migrate` command logged.
fn applied(log: &str) -> u64 {
    log.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| v["fields"]["applied"].as_u64())
        .unwrap_or_else(|| panic!("no applied count in:\n{log}"))
}

/// Stops a cluster a failed test left running (the binary stops its own).
struct Cluster(PathBuf);

impl Drop for Cluster {
    fn drop(&mut self) {
        let pgdata = self.0.join("postgres");
        if pgdata.join("postmaster.pid").exists() {
            let _ = Command::new(bin_dir(&self.0).join("pg_ctl"))
                .args(["stop", "-m", "immediate", "-D"])
                .arg(&pgdata)
                .output();
        }
    }
}

fn bin_dir(data_dir: &Path) -> PathBuf {
    fs::read_dir(data_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path().join("bin"))
        .find(|p| p.join("postgres").is_file())
        .expect("installed bundle")
}

/// `cmd` inside an empty network namespace (loopback only), mapped back to
/// the calling user: `initdb` refuses to run as root.
fn offline(cmd: &Command) -> Option<Command> {
    let probe = Command::new("unshare").args(["-rn", "true"]).output();
    if !probe.is_ok_and(|o| o.status.success()) {
        eprintln!("skipped: unprivileged network namespaces are unavailable");
        return None;
    }
    let id =
        |flag| String::from_utf8(Command::new("id").arg(flag).output().unwrap().stdout).unwrap();
    let mut wrapped = Command::new("unshare");
    wrapped
        .args(["-rn", "sh", "-c"])
        .arg(r#"u=$1 g=$2; shift 2; ip link set lo up && exec unshare --user --map-user="$u" --map-group="$g" -- "$@""#)
        .args(["sh", id("-u").trim(), id("-g").trim()])
        .arg(cmd.get_program())
        .args(cmd.get_args())
        .env_clear()
        .envs(cmd.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .current_dir(repo());
    Some(wrapped)
}

#[test]
fn embedded_mode_starts_and_restarts_without_network() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    let mut migrate = octipus(&data, tmp.path());
    migrate.arg("migrate");
    let Some(mut cmd) = offline(&migrate) else {
        return;
    };
    // The probe below proves the namespace really has no route out.
    let net = Command::new("unshare")
        .args([
            "-rn",
            "sh",
            "-c",
            "ip link set lo up && exec getent ahosts github.com",
        ])
        .output()
        .unwrap();
    assert!(
        !net.status.success(),
        "the test namespace reaches the network"
    );

    let first = ok(&cmd.output().unwrap());
    assert!(applied(&first) > 200, "{first}");
    // Restart on the existing cluster, still offline: nothing left to apply.
    let second = ok(&cmd.output().unwrap());
    assert_eq!(applied(&second), 0, "{second}");
    assert!(
        !data.join("postgres/postmaster.pid").exists(),
        "server left running"
    );
    assert!(!data.join("postgres.json").exists());
    let mode = |p: &Path| {
        std::os::unix::fs::PermissionsExt::mode(&fs::metadata(p).unwrap().permissions()) & 0o777
    };
    assert_eq!(mode(&data.join("postgres.credentials")), 0o600);
    assert!(!data.join("postgres.pwfile").exists());
}

#[test]
fn embedded_mode_refuses_a_pglite_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("PG_VERSION"), "18\n").unwrap();
    let out = octipus(&data, tmp.path()).arg("migrate").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("import-pglite"));
}

/// Every file under `dir`, by relative path.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(
                    p.strip_prefix(dir).unwrap().to_path_buf(),
                    fs::read(&p).unwrap(),
                );
            }
        }
    }
    out
}

fn node_ready() -> bool {
    let pglite = repo().join("node_modules/@electric-sql/pglite/package.json");
    let node = Command::new("node").arg("--version").output();
    pglite.is_file() && node.is_ok_and(|o| o.status.success())
}

#[test]
#[allow(clippy::too_many_lines)] // one end-to-end scenario
fn import_pglite_keeps_every_row() {
    if !node_ready() {
        eprintln!("skipped: node or node_modules/@electric-sql/pglite is missing");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    // A PGlite directory as Node's embedded mode leaves it: migrated, with rows.
    let secret = "s".repeat(40);
    ok(&Command::new(repo().join("node_modules/.bin/tsx"))
        .args(["--import", "./scripts/md-loader.mjs", "scripts/migrate.ts"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", tmp.path())
        .env("ENV_FILE", "/dev/null")
        .env("STORAGE_MODE", "embedded")
        .env("DATA_DIR", &data)
        .env("LOG_LEVEL", "error")
        .env("MASTER_KEY", &secret)
        .env("JWT_SECRET", &secret)
        .env("SESSION_SECRET", &secret)
        .current_dir(repo())
        .output()
        .unwrap());
    let rows = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pglite_rows.sql");
    ok(&Command::new("node")
        .args(["--input-type=module", "-e"])
        .arg(format!(
            "import {{ readFileSync }} from 'node:fs'; import {{ PGlite }} from '@electric-sql/pglite'; \
             import {{ vector }} from '@electric-sql/pglite-pgvector'; \
             const db = await PGlite.create({{ dataDir: {data:?}, extensions: {{ vector }} }}); \
             await db.exec(readFileSync({rows:?}, 'utf8')); await db.close();"
        ))
        .current_dir(repo())
        .output()
        .unwrap());
    let before = tree(&data);

    let log = ok(&octipus(&data, tmp.path())
        .args(["import-pglite", "--node-install"])
        .arg(repo())
        .output()
        .unwrap());
    assert!(log.contains("PGlite data verified"), "{log}");
    let backup = fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains("data.pglite-backup-"))
        .expect("backup directory");
    assert!(tree(&backup) == before, "the PGlite original changed");
    assert!(
        !fs::read_dir(tmp.path()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".octipus-pglite-import-")
        }),
        "scratch copy left behind"
    );

    // The migration journal came along: nothing to apply on the imported data.
    let log = ok(&octipus(&data, tmp.path()).arg("migrate").output().unwrap());
    assert_eq!(applied(&log), 0, "{log}");

    // The rows, read back from the native cluster as the superuser.
    let bin = bin_dir(&data);
    let creds: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(data.join("postgres.credentials")).unwrap())
            .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    ok(&Command::new(bin.join("pg_ctl"))
        .args(["start", "-w", "-D"])
        .arg(data.join("postgres"))
        .arg("-o")
        .arg(format!("-p {port} -c listen_addresses=127.0.0.1"))
        .arg("-l")
        .arg(tmp.path().join("pg.log"))
        .output()
        .unwrap());
    let url = format!(
        "postgres://postgres:{}@127.0.0.1:{port}/octipus",
        creds["superuser"].as_str().unwrap()
    );
    let sql = "SELECT username || ' ' || preferences::text || ' ' || created_at FROM users; \
               SELECT name FROM organizations; SELECT role FROM org_members; \
               SELECT vector_dims(embedding) || ' ' || content_tsv::text || ' ' || array_to_string(section_path, '/') FROM embeddings; \
               SELECT count(*) FROM pg_tables WHERE schemaname = 'public' AND tableowner <> 'octipus'; \
               SELECT rolbypassrls FROM pg_roles WHERE rolname = 'octipus'; \
               SELECT extversion FROM pg_extension WHERE extname = 'vector';";
    let out = ok(&Command::new(bin.join("psql"))
        .args(["-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-d", &url, "-c"])
        .arg(format!("SET TimeZone = 'UTC'; {sql}"))
        .output()
        .unwrap());
    let lines: Vec<&str> = out
        .lines()
        .filter(|l| !l.is_empty() && *l != "SET")
        .collect();
    assert_eq!(
        lines,
        [
            r#"ada {"langs": ["de", "en"], "theme": "dark"} 2026-01-02 03:04:05.678+00"#,
            "Acme Größe ✓",
            "owner",
            "1024 'hallo':1 'welt':2 'ünïcödé':3 Intro/Teil 2",
            "0",
            "f",
            "0.8.7",
        ],
        "{out}"
    );
    ok(&Command::new(bin.join("pg_ctl"))
        .args(["stop", "-w", "-D"])
        .arg(data.join("postgres"))
        .output()
        .unwrap());
}
