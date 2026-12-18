//! `STORAGE_MODE=embedded` (plan item 4g, decision D1): the bundled Postgres
//! starts without network access, and `octipus import-pglite` moves a Node
//! embedded-mode (PGlite) directory over without losing data.
#![cfg(unix)]
// Test-only helpers outside #[test] fns panic on setup failure by design.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../crates/octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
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
fn offline(cmd: &Command) -> Command {
    let probe = Command::new("unshare")
        .args(["-rn", "true"])
        .output()
        .expect("offline acceptance test requires unshare");
    assert!(
        probe.status.success(),
        "offline acceptance test requires unprivileged network namespaces: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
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
    wrapped
}

#[test]
fn embedded_mode_starts_and_restarts_without_network() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    let mut migrate = octipus(&data, tmp.path());
    migrate.arg("migrate");
    let mut cmd = offline(&migrate);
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

    let started = std::time::Instant::now();
    let first = ok(&cmd.output().unwrap());
    eprintln!(
        "offline fresh install and migration: {:?}",
        started.elapsed()
    );
    assert!(applied(&first) > 200, "{first}");
    // Restart on the existing cluster, still offline: nothing left to apply.
    let started = std::time::Instant::now();
    let second = ok(&cmd.output().unwrap());
    eprintln!("offline restart and migration: {:?}", started.elapsed());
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

#[test]
fn import_refuses_missing_or_non_pglite_sources_without_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data with spaces");
    let out = octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("holds no PGlite database"));
    assert!(!data.exists());
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);

    fs::create_dir(&data).unwrap();
    fs::write(data.join("keep.bin"), [0, 255, 10]).unwrap();
    let before = tree(&data);
    let out = octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("holds no PGlite database"));
    assert_eq!(tree(&data), before);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn import_missing_node_rolls_back_original_and_stops_cluster() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data with spaces");
    let _cluster = Cluster(data.clone());
    fs::create_dir_all(data.join("nested empty")).unwrap();
    fs::write(data.join("PG_VERSION"), "18\n").unwrap();
    fs::write(data.join("nested empty/keep.bin"), [0, 255, 10]).unwrap();
    let before = tree(&data);
    let out = octipus(&data, tmp.path())
        .args(["import-pglite", "--node"])
        .arg(tmp.path().join("missing-node"))
        .arg("--node-install")
        .arg(node_reference())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("cannot run"), "{error}");
    assert!(error.contains("DATA_DIR is unchanged"), "{error}");
    assert_eq!(tree(&data), before);
    assert!(data.join("nested empty").is_dir());
    // Both backup and scratch must be gone, and the fresh native cluster
    // must have stopped before its directory was removed during rollback.
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn import_rejects_symlink_without_modifying_source_or_target() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let target = tmp.path().join("outside.txt");
    fs::create_dir(&data).unwrap();
    fs::write(data.join("PG_VERSION"), "18\n").unwrap();
    fs::write(&target, b"untouched").unwrap();
    std::os::unix::fs::symlink(&target, data.join("link")).unwrap();

    let out = octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("unexpected non-file"), "{error}");
    assert!(error.contains("DATA_DIR is unchanged"), "{error}");
    assert_eq!(fs::read_link(data.join("link")).unwrap(), target);
    assert_eq!(fs::read(&target).unwrap(), b"untouched");
    assert_eq!(fs::read_to_string(data.join("PG_VERSION")).unwrap(), "18\n");
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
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
    let pglite = node_reference().join("node_modules/@electric-sql/pglite/package.json");
    let node = Command::new("node").arg("--version").output();
    pglite.is_file() && node.is_ok_and(|o| o.status.success())
}

#[test]
#[allow(clippy::too_many_lines)] // one end-to-end scenario
fn import_pglite_keeps_every_row() {
    assert!(
        node_ready(),
        "PGlite upgrade acceptance test requires node and node_modules/@electric-sql/pglite"
    );
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    // A PGlite directory as Node's embedded mode leaves it: migrated, with rows.
    let secret = "s".repeat(40);
    ok(
        &Command::new(node_reference().join("node_modules/.bin/tsx"))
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
            .current_dir(node_reference())
            .output()
            .unwrap(),
    );
    let rows = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pglite_rows.sql");
    ok(&Command::new("node")
        .args(["--input-type=module", "-e"])
        .arg(format!(
            "import {{ readFileSync }} from 'node:fs'; import {{ PGlite }} from '@electric-sql/pglite'; \
             import {{ vector }} from '@electric-sql/pglite-pgvector'; \
             const db = await PGlite.create({{ dataDir: {data:?}, extensions: {{ vector }} }}); \
             await db.exec(readFileSync({rows:?}, 'utf8')); await db.close();"
        ))
        .current_dir(node_reference())
        .output()
        .unwrap());
    let before = tree(&data);

    let started = std::time::Instant::now();
    let log = ok(&octipus(&data, tmp.path())
        .args(["import-pglite", "--node-install"])
        .arg(node_reference())
        .output()
        .unwrap());
    assert!(log.contains("PGlite data verified"), "{log}");
    eprintln!(
        "PGlite fixture dump, restore and verification: {:?}",
        started.elapsed()
    );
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

/// The `data` group's vault, unused by `csv_query`.
struct NoVault;

impl octipus_tools::DataHost for NoVault {
    async fn connections(
        &self,
        _user_id: &str,
        _workspace_id: Option<&str>,
    ) -> Result<Vec<octipus_tools::data::Connection>, String> {
        Ok(Vec::new())
    }
    async fn get_for_agent(
        &self,
        _user_id: &str,
        _agent_id: &str,
        _name: &str,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// `csv_query` runs on the cluster's `octipus_scratch` database as its own
/// role (a32da77c): it answers over the file, and neither reaches nor names
/// an application table; the role cannot even connect to the application
/// database, which the application role still owns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // one scenario: provision, start, probe, stop
async fn csv_query_runs_on_the_scratch_database_and_cannot_read_application_tables() {
    use sqlx::Connection as _;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    let mut migrate = octipus(&data, tmp.path());
    migrate.arg("migrate");
    ok(&migrate.output().unwrap());

    let credentials: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(data.join("postgres.credentials")).unwrap())
            .unwrap();
    let pw = |k: &str| credentials[k].as_str().unwrap().to_owned();
    assert!(!pw("scratch").is_empty());
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let started = Command::new(bin_dir(&data).join("pg_ctl"))
        .args(["start", "-w", "-D"])
        .arg(data.join("postgres"))
        .arg("-l")
        .arg(data.join("postgres/test.log"))
        .arg("-o")
        .arg(format!("-p {port} -c listen_addresses=127.0.0.1"))
        .output()
        .unwrap();
    ok(&started);
    let url = |user: &str, password: &str, db: &str| {
        format!("postgres://{user}:{password}@127.0.0.1:{port}/{db}")
    };
    let scratch = url("octipus_scratch", &pw("scratch"), "octipus_scratch");

    // The application role keeps its database; the scratch role is shut out.
    let mut app = sqlx::PgConnection::connect(&url("octipus", &pw("app"), "octipus"))
        .await
        .unwrap();
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&mut app)
        .await
        .unwrap();
    assert!(users >= 0);
    app.close().await.unwrap();
    let refused = sqlx::PgConnection::connect(&url("octipus_scratch", &pw("scratch"), "octipus"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("permission denied for database"),
        "{refused}"
    );

    let user = "11111111-1111-4111-8111-111111111111";
    let root = tmp.path().join("ws");
    let files = root.join(format!("users/{user}/workspaces/default/files"));
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("t.csv"), "a,b\n1,x\n2,y\n").unwrap();
    let workspace = octipus_tools::WorkspaceConfig {
        root_path: root.to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    };
    let group: std::sync::Arc<dyn octipus_tools::ToolGroup> = std::sync::Arc::new(
        octipus_tools::Data::new(NoVault, workspace, Some(scratch.clone())),
    );
    let ctx = octipus_tools::ToolContext {
        agent_id: "agent-1".into(),
        user_id: user.into(),
        ..octipus_tools::ToolContext::default()
    };
    let run = |query: &str| {
        let (g, ctx) = (std::sync::Arc::clone(&group), ctx.clone());
        let args = serde_json::json!({ "path": "t.csv", "query": query });
        tokio::task::spawn_blocking(move || {
            octipus_tools::call(g.as_ref(), "csv_query", args.as_object().unwrap(), &ctx).unwrap()
        })
    };
    let rows = run("select a, b from data order by a").await.unwrap();
    assert_eq!(rows["rowCount"], 2, "{rows}");
    for query in [
        "select * from users",
        "select * from octipus.public.users",
        "select * from public.sessions",
    ] {
        let out = run(query).await.unwrap();
        let err = out["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("does not exist") || err.contains("cross-database"),
            "{query}: {out}"
        );
    }
    // Nothing of the application in the scratch database's catalog either.
    let mut conn = sqlx::PgConnection::connect(&scratch).await.unwrap();
    let tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema')",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(tables, 0);
    let created = sqlx::raw_sql("CREATE TABLE public.kept (x int)")
        .execute(&mut conn)
        .await
        .unwrap_err()
        .to_string();
    assert!(created.contains("permission denied"), "{created}");
    conn.close().await.unwrap();

    let stopped = Command::new(bin_dir(&data).join("pg_ctl"))
        .args(["stop", "-m", "fast", "-D"])
        .arg(data.join("postgres"))
        .output()
        .unwrap();
    ok(&stopped);
}
