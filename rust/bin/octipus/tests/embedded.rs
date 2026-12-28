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

fn assert_pglite_upgrade_migrations(log: &str) {
    // The fixture carries the frozen Node journal. Upgrade only applies the
    // later Rust migrations, without replaying what was imported.
    let migrations = octipus_db::read_migrations(&repo().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    let fixture_watermark = migrations
        .iter()
        .find(|migration| migration.tag == "0213_parallel_plan_items")
        .expect("frozen PGlite fixture journal entry")
        .when;
    let expected: Vec<&str> = migrations
        .iter()
        .filter(|migration| migration.when > fixture_watermark)
        .map(|migration| migration.tag.as_str())
        .collect();
    let applied_tags: Vec<String> = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["fields"]["message"] == "applying migration")
        .filter_map(|event| event["fields"]["tag"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(applied_tags, expected, "{log}");
    assert_eq!(
        applied(log),
        u64::try_from(expected.len()).unwrap(),
        "{log}"
    );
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

/// A killed server leaves its Postgres running. The next start stops that one,
/// and what the cluster holds survives a power cut too (`fsync`).
#[test]
fn a_killed_server_starts_again() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    ok(&octipus(&data, tmp.path()).arg("migrate").output().unwrap());
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = octipus(&data, tmp.path())
        .arg("serve")
        .env("API_HOST", "127.0.0.1")
        .env("API_PORT", port.to_string())
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env("SESSION_SECRET", "test-only-session-secret-0123456789")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let info = data.join("postgres.json");
    let end = std::time::Instant::now() + std::time::Duration::from_mins(1);
    while !info.exists() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(data.join("postgres/postmaster.pid").exists());

    let log = ok(&octipus(&data, tmp.path()).arg("migrate").output().unwrap());
    assert!(log.contains("left its Postgres running"), "{log}");
    assert_eq!(applied(&log), 0);
    let options = fs::read_to_string(data.join("postgres/postmaster.opts")).unwrap();
    assert!(options.contains("fsync=on"), "{options}");
    assert!(!data.join("postgres/postmaster.pid").exists());
}

/// Every embedded entry point (`migrate` here, as `octi update` and a
/// re-run installer call it) imports a PGlite directory first; a failed
/// import leaves it as it was and starts nothing.
#[test]
fn embedded_start_imports_a_pglite_dir_and_keeps_it_on_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("PG_VERSION"), "18\n").unwrap();
    let before = tree(&data);
    let out = octipus(&data, tmp.path()).arg("migrate").output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("DATA_DIR is unchanged"), "{error}");
    assert_eq!(tree(&data), before);
    assert_eq!(entries(tmp.path()).len(), 1);
}

/// A directory left by a killed import: `postgres/` and the bundle, as
/// `embedded::start` lays them out.
fn fake_native(dir: &Path) {
    fs::create_dir_all(dir.join("postgres")).unwrap();
    fs::write(dir.join("postgres/PG_VERSION"), "18\n").unwrap();
    fs::write(dir.join("postgres.credentials"), "{}").unwrap();
}

/// Resume after each persistent step following the guard's verdict.
#[test]
fn import_resumes_an_interrupted_activation() {
    for (in_backup, already_activated) in [(false, false), (true, false), (true, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let staging = tmp.path().join(".data.pglite-import");
        let backup = tmp.path().join("data.pglite-backup-1");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("PG_VERSION"), "18\n").unwrap();
        fs::write(data.join("keep.bin"), [0, 255, 10]).unwrap();
        let original = tree(&data);
        fake_native(&staging);
        let imported = tree(&staging);
        fs::write(
            tmp.path().join(".data.pglite-import.verified"),
            backup.to_str().unwrap(),
        )
        .unwrap();
        let aside = if in_backup {
            backup.clone()
        } else {
            tmp.path().join(".data.pglite-import.original")
        };
        fs::rename(&data, &aside).unwrap();
        if already_activated {
            fs::rename(&staging, &data).unwrap();
        }
        let out = octipus(&data, tmp.path())
            .arg("import-pglite")
            .output()
            .unwrap();
        ok(&out);
        let state = format!("in_backup={in_backup}, already_activated={already_activated}");
        assert_eq!(tree(&data), imported, "{state}");
        assert_eq!(tree(&backup), original, "{state}");
        assert_eq!(entries(tmp.path()), ["data", "data.pglite-backup-1"]);
    }
}

/// Interrupted before the guard's verdict, after the original was moved
/// aside (no marker yet), or with a marker an older binary wrote before its
/// guard (`data` still PGlite): a write to the original during the
/// conversion must not be left behind in a backup. The next run puts the
/// written original back, drops the stale staging cluster and imports
/// again (failing here on the stand-in, which has no `pg_control`).
#[test]
fn import_never_activates_staging_the_guard_did_not_pass() {
    for legacy_marker in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let staging = tmp.path().join(".data.pglite-import");
        let marker = tmp.path().join(".data.pglite-import.verified");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("PG_VERSION"), "18\n").unwrap();
        fake_native(&staging);
        // The late write the interrupted guard would have caught.
        fs::write(data.join("late.bin"), [1, 2, 3]).unwrap();
        let written = tree(&data);
        if legacy_marker {
            let backup = tmp.path().join("data.pglite-backup-1");
            fs::write(&marker, backup.to_str().unwrap()).unwrap();
        } else {
            fs::rename(&data, tmp.path().join(".data.pglite-import.original")).unwrap();
        }
        let out = octipus(&data, tmp.path())
            .arg("import-pglite")
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "legacy_marker={legacy_marker}");
        assert!(
            error.contains("pg_control"),
            "legacy_marker={legacy_marker}: {error}"
        );
        assert_eq!(tree(&data), written, "legacy_marker={legacy_marker}");
        assert_eq!(
            entries(tmp.path()),
            ["data"],
            "legacy_marker={legacy_marker}"
        );
    }
}

#[test]
fn import_preserves_both_directories_when_data_dir_was_recreated() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let original = tmp.path().join(".data.pglite-import.original");
    let staging = tmp.path().join(".data.pglite-import");
    let pending_marker = tmp.path().join(".data.pglite-import.verified.tmp");
    for (dir, bytes) in [(&original, b"old"), (&data, b"new")] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("PG_VERSION"), "18\n").unwrap();
        fs::write(dir.join("keep.bin"), bytes).unwrap();
    }
    fake_native(&staging);
    let backup = tmp.path().join("data.pglite-backup-1");
    fs::write(&pending_marker, backup.to_str().unwrap()).unwrap();

    let original_tree = tree(&original);
    let new_tree = tree(&data);
    let staging_tree = tree(&staging);
    let out = octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("was recreated meanwhile"), "{error}");
    assert_eq!(tree(&original), original_tree);
    assert_eq!(tree(&data), new_tree);
    assert_eq!(tree(&staging), staging_tree);
    assert!(!backup.exists());

    fs::rename(&data, tmp.path().join("recreated")).unwrap();
    let retry = octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&retry.stderr);
    assert!(!retry.status.success());
    // The recovered fixture has no pg_control. A fresh conversion must
    // reach that error instead of promoting the abandoned staging cluster.
    assert!(error.contains("pg_control"), "{error}");
    assert_eq!(tree(&data), original_tree);
    assert_eq!(tree(&tmp.path().join("recreated")), new_tree);
    assert_eq!(entries(tmp.path()), ["data", "recreated"]);
}

#[test]
fn import_discards_a_partial_marker_and_imports_again() {
    // A marker cut short (empty, half a path, or a path outside the
    // backup naming) must not block every later start.
    for partial in ["", "/tm", "/elsewhere/data.pglite-backup-1"] {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let marker = tmp.path().join(".data.pglite-import.verified");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("PG_VERSION"), "18\n").unwrap();
        let original = tree(&data);
        fake_native(&tmp.path().join(".data.pglite-import"));
        fs::write(&marker, partial).unwrap();
        fs::write(tmp.path().join(".data.pglite-import.verified.tmp"), "/x").unwrap();
        for attempt in 0..2 {
            let out = octipus(&data, tmp.path())
                .arg("import-pglite")
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success());
            // PG_VERSION without a cluster: the fresh import reaches the
            // pg_control step instead of failing on the marker.
            assert!(
                error.contains("pg_control"),
                "{partial:?} #{attempt}: {error}"
            );
            assert!(!marker.exists(), "{partial:?} #{attempt}");
            assert_eq!(tree(&data), original, "{partial:?} #{attempt}");
            assert_eq!(entries(tmp.path()), ["data"], "{partial:?} #{attempt}");
        }
    }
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
    assert_eq!(entries(tmp.path()).len(), 0);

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
    assert_eq!(entries(tmp.path()).len(), 1);
}

#[test]
fn import_failure_rolls_back_original_and_stops_cluster() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data with spaces");
    let _cluster = Cluster(data.clone());
    fs::create_dir_all(data.join("nested empty")).unwrap();
    fs::write(data.join("PG_VERSION"), "18\n").unwrap();
    fs::write(data.join("nested empty/keep.bin"), [0, 255, 10]).unwrap();
    let before = tree(&data);
    // An unverified staging directory of a killed import is discarded.
    fake_native(&tmp.path().join(".data with spaces.pglite-import"));
    // PG_VERSION without a cluster: the copy has no pg_control to correct.
    let out = octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("pg_control"), "{error}");
    assert!(error.contains("DATA_DIR is unchanged"), "{error}");
    assert_eq!(tree(&data), before);
    assert!(data.join("nested empty").is_dir());
    // Staging and scratch must be gone, and the fresh native cluster must
    // have stopped before its directory was removed during rollback.
    assert_eq!(entries(tmp.path()).len(), 1);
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
    assert_eq!(entries(tmp.path()).len(), 2);
}

/// The PGlite fixture (`tests/fixtures/pglite_data.tar.xz`), unpacked
/// as `<dir>/data`.
fn unpack_fixture(dir: &Path) -> PathBuf {
    unpack(dir, "pglite_data.tar.xz")
}

/// A fixture archive of `tests/fixtures`, unpacked as `<dir>/data`.
fn unpack(dir: &Path, archive: &str) -> PathBuf {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(archive);
    ok(&Command::new("tar")
        .arg("-xJf")
        .arg(&fixture)
        .arg("-C")
        .arg(dir)
        .output()
        .unwrap());
    dir.join("data")
}

/// Two overlapping imports of one `DATA_DIR`: the per-directory lock lets
/// one convert while the other waits, then sees the finished import and
/// succeeds without touching it.
#[test]
fn overlapping_imports_convert_once() {
    let tmp = tempfile::tempdir().unwrap();
    let data = unpack_fixture(tmp.path());
    let _cluster = Cluster(data.clone());
    let before = tree(&data);
    let runs: Vec<_> = (0..2)
        .map(|_| {
            octipus(&data, tmp.path())
                .arg("import-pglite")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let logs: Vec<String> = runs
        .into_iter()
        .map(|c| ok(&c.wait_with_output().unwrap()))
        .collect();
    let converted = logs
        .iter()
        .filter(|l| l.contains("PGlite data verified"))
        .count();
    assert_eq!(converted, 1, "{logs:#?}");
    assert!(
        logs.iter()
            .any(|l| l.contains("already imported by another process")),
        "{logs:#?}"
    );
    let left = entries(tmp.path());
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left[1].starts_with("data.pglite-backup-"), "{left:?}");
    assert!(
        tree(&tmp.path().join(&left[1])) == before,
        "the PGlite original changed"
    );
    let log = ok(&octipus(&data, tmp.path()).arg("migrate").output().unwrap());
    assert_pglite_upgrade_migrations(&log);
}

/// A `DATA_DIR` the Node backend still runs on is refused, unchanged; a
/// `postmaster.pid` left by a killed Node is not.
#[test]
fn import_refuses_a_live_legacy_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    fs::create_dir(&data).unwrap();
    fs::write(data.join("PG_VERSION"), "18\n").unwrap();
    // What PGlite 0.5 writes while open (its PID is always -42).
    fs::write(
        data.join("postmaster.pid"),
        "-42\n/pglite/data\n1797635693\n5432\n\n\n 38752293         1\n",
    )
    .unwrap();
    let before = tree(&data);
    // A stand-in writer holding a relation file open, as PGlite does.
    let mut writer = Command::new("sh")
        .args(["-c", r#"exec 3<"$1"; exec sleep 60"#, "sh"])
        .arg(data.join("PG_VERSION"))
        .spawn()
        .unwrap();
    let holds = || {
        fs::read_dir(format!("/proc/{}/fd", writer.id()))
            .unwrap()
            .any(|fd| fs::read_link(fd.unwrap().path()).is_ok_and(|t| t.starts_with(&data)))
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !holds() {
        assert!(
            std::time::Instant::now() < deadline,
            "writer never opened its file"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    for command in ["migrate", "import-pglite"] {
        let out = octipus(&data, tmp.path()).arg(command).output().unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{command}: {error}");
        assert!(
            error.contains("stop the old Octipus process first"),
            "{command}: {error}"
        );
        assert!(
            error.contains(&writer.id().to_string()),
            "{command}: {error}"
        );
        assert_eq!(tree(&data), before, "{command}");
        assert_eq!(entries(tmp.path()), ["data"], "{command}");
    }
    writer.kill().unwrap();
    writer.wait().unwrap();
    // Stale lock file: the import goes ahead (and fails later on this
    // stand-in, which has no pg_control).
    let out = octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("pg_control"), "{error}");
    assert_eq!(tree(&data), before);
}

/// The old backend started, wrote and stopped while the copy was converted:
/// no open file is left to see, but the original changed after the copy. The
/// import puts it back unchanged instead of activating the stale copy, and
/// the next run imports the changed original.
#[test]
fn import_refuses_a_write_during_conversion() {
    let tmp = tempfile::tempdir().unwrap();
    let data = unpack_fixture(tmp.path());
    let _cluster = Cluster(data.clone());
    let staging = tmp.path().join(".data.pglite-import");
    let mut import = octipus(&data, tmp.path())
        .arg("import-pglite")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_mins(2);
    while !staging.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "conversion never started"
        );
        assert!(import.try_wait().unwrap().is_none(), "import ended early");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // Start, write, stop: PGlite's lock file comes and goes, a file is
    // rewritten (same bytes, new modification time).
    let pid = data.join("postmaster.pid");
    fs::write(&pid, "-42\n").unwrap();
    let version = fs::read(data.join("PG_VERSION")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(data.join("PG_VERSION"), &version).unwrap();
    fs::remove_file(&pid).unwrap();
    let before = tree(&data);
    let out = import.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{error}");
    assert!(error.contains("changed during the import"), "{error}");
    assert!(tree(&data) == before, "the PGlite original changed");
    assert_eq!(entries(tmp.path()), ["data"]);
    let log = ok(&octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap());
    assert!(log.contains("PGlite data verified"), "{log}");
    let left = entries(tmp.path());
    assert!(left[1].starts_with("data.pglite-backup-"), "{left:?}");
}

/// Names in `dir`, without the import lock file (kept by design).
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.ends_with(".pglite-import.lock"))
        .collect();
    names.sort();
    names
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

#[test]
#[allow(clippy::too_many_lines)] // one end-to-end scenario
fn import_pglite_keeps_every_row() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _cluster = Cluster(data.clone());
    // A PGlite directory as Node's embedded mode leaves it, migrated and with
    // the rows of tests/fixtures/pglite_rows.sql. The last Node version made
    // it, so it cannot be made again.
    unpack_fixture(tmp.path());
    let before = tree(&data);

    // Simulate an interrupted older upgrade with a foreign marker and a
    // staging directory that must be discarded before the real import.
    let staging = tmp.path().join(".data.pglite-import");
    let marker = tmp.path().join(".data.pglite-import.verified");
    let foreign = tmp.path().join("elsewhere/data.pglite-backup-1");
    fake_native(&staging);
    fs::write(&marker, foreign.to_str().unwrap()).unwrap();
    let temp_marker = tmp.path().join(".data.pglite-import.verified.tmp");
    fs::write(&temp_marker, "").unwrap();

    let started = std::time::Instant::now();
    // The shipped upgrade path: `octi update` and a re-run installer call
    // `migrate`, which imports first.
    let log = ok(&octipus(&data, tmp.path()).arg("migrate").output().unwrap());
    assert!(log.contains("PGlite data verified"), "{log}");
    assert_pglite_upgrade_migrations(&log);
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
    assert!(!staging.exists());
    assert!(!marker.exists());
    assert!(!temp_marker.exists());
    assert!(!foreign.exists());
    let rerun = ok(&octipus(&data, tmp.path()).arg("migrate").output().unwrap());
    assert_eq!(applied(&rerun), 0, "{rerun}");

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
               SELECT seq || ' ' || score || ' ' || payload || ' ' || created_at FROM kv_queue ORDER BY seq; \
               SELECT nextval(pg_get_serial_sequence('kv_queue', 'seq')); \
               SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'kv_queue'::regclass ORDER BY adnum; \
               SELECT to_regclass('public.session_file_products') IS NOT NULL; \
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
            "1 -9007199254740993 first 2026-01-02 03:04:05+00",
            "2 9223372036854775807 second 2026-01-02 03:04:06+00",
            "3",
            "gen_random_uuid()",
            "nextval('kv_queue_seq_seq'::regclass)",
            "now()",
            "t",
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

/// Octipus v0.1 and v0.2 shipped PGlite 0.3: a Postgres 17 cluster the
/// bundled Postgres 18 cannot open, with the data in `template1`. The import
/// serves it with the Postgres 17 server bundle; the documented upgrade
/// (`migrate`, run by `scripts/update.sh`) then applies every migration
/// released after v0.2.
#[cfg(feature = "legacy-pglite-import")]
#[test]
fn import_pglite_upgrades_a_v0_2_postgres_17_cluster() {
    let tmp = tempfile::tempdir().unwrap();
    // Made by tag v0.2's own migrator, with the rows of pglite17_rows.sql.
    let data = unpack(tmp.path(), "pglite17_data.tar.xz");
    let _cluster = Cluster(data.clone());
    assert_eq!(fs::read_to_string(data.join("PG_VERSION")).unwrap(), "17\n");
    let before = tree(&data);

    let log = ok(&octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap());
    assert!(log.contains("PGlite data verified"), "{log}");
    assert_eq!(
        fs::read_to_string(data.join("postgres/PG_VERSION")).unwrap(),
        "18\n"
    );
    let backup = fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains("data.pglite-backup-"))
        .expect("backup directory");
    assert!(tree(&backup) == before, "the PGlite original changed");
    assert!(
        !entries(tmp.path())
            .iter()
            .any(|e| e.starts_with(".octipus-pglite-import-")),
        "scratch copy (with the Postgres 17 server) left behind"
    );
    let rows = "SELECT username || ' ' || preferences::text || ' ' || created_at FROM users; \
                SELECT name FROM organizations; SELECT role FROM org_members;";
    assert_eq!(
        query(
            &data,
            tmp.path(),
            &format!(
                "{rows} SELECT vector_dims(embedding) || ' ' || content FROM embeddings; \
                 SELECT count(*) FROM drizzle.__drizzle_migrations;"
            )
        ),
        [
            r#"ada {"langs": ["de", "en"], "theme": "dark"} 2026-01-02 03:04:05.678"#,
            "Acme Größe ✓",
            "owner",
            "768 Hallo Welt — ünïcödé",
            "42",
        ]
    );

    let log = ok(&octipus(&data, tmp.path()).arg("migrate").output().unwrap());
    assert!(applied(&log) > 0, "v0.3+ migrations must apply:\n{log}");
    // Migration 0045 drops the 768-dimension embeddings on purpose (Node does
    // the same); the backfill re-embeds the sources.
    assert_eq!(
        query(
            &data,
            tmp.path(),
            &format!(
                "{rows} SELECT count(*) FROM embeddings; \
                 SELECT count(*) FROM pg_tables WHERE schemaname = 'public' AND tableowner <> 'octipus'; \
                 SELECT extversion FROM pg_extension WHERE extname = 'vector';"
            )
        ),
        [
            r#"ada {"langs": ["de", "en"], "theme": "dark"} 2026-01-02 03:04:05.678+00"#,
            "Acme Größe ✓",
            "owner",
            "0",
            "0",
            "0.8.7",
        ]
    );
}

/// Rows of `sql`, run as the superuser on the stopped embedded cluster of
/// `data` (started and stopped around it).
/// Without the `legacy-pglite-import` feature the binary has no Postgres 17:
/// a v0.2 import says how to get one and leaves the data as it was.
#[cfg(not(feature = "legacy-pglite-import"))]
#[test]
fn import_pglite_of_a_v0_2_cluster_names_the_feature() {
    let tmp = tempfile::tempdir().unwrap();
    let data = unpack(tmp.path(), "pglite17_data.tar.xz");
    let before = tree(&data);
    let out = octipus(&data, tmp.path())
        .arg("import-pglite")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("--features legacy-pglite-import"), "{error}");
    assert!(tree(&data) == before, "the PGlite original changed");
}

#[cfg(feature = "legacy-pglite-import")]
fn query(data: &Path, scratch: &Path, sql: &str) -> Vec<String> {
    let bin = bin_dir(data);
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
        .arg(scratch.join("pg.log"))
        .output()
        .unwrap());
    let url = format!(
        "postgres://postgres:{}@127.0.0.1:{port}/octipus",
        creds["superuser"].as_str().unwrap()
    );
    let out = Command::new(bin.join("psql"))
        .args(["-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-d", &url, "-c"])
        .arg(format!("SET TimeZone = 'UTC'; {sql}"))
        .output()
        .unwrap();
    ok(&Command::new(bin.join("pg_ctl"))
        .args(["stop", "-w", "-D"])
        .arg(data.join("postgres"))
        .output()
        .unwrap());
    ok(&out)
        .lines()
        .filter(|l| !l.is_empty() && *l != "SET")
        .map(str::to_owned)
        .collect()
}
