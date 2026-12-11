//! Isolated backup boundary checks; no live database or credentials required.
use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, Utc};
use octipus_cli::backup::{self, Check, Manifest, Part, RestoreOpts, VaultInfo};
use sha2::{Digest, Sha256};

fn manifest(id: &str, ok: bool) -> Manifest {
    Manifest {
        format: 1,
        id: id.into(),
        created_at: "2026-01-01T00:00:00.000Z".into(),
        reason: "manual".into(),
        octipus_version: "test".into(),
        storage_mode: "external".into(),
        database: Part {
            file: "database.dump".into(),
            kind: Some("pg_dump".into()),
            bytes: 4,
            sha256: format!("{:x}", Sha256::digest(b"dump")),
            root: None,
        },
        vault: VaultInfo {
            rows: 0,
            key_checked: false,
        },
        files: None,
        verified: Some(Check {
            at: "initial".into(),
            ok,
            problems: vec![],
        }),
        rechecked: None,
    }
}

#[allow(clippy::unwrap_used)]
fn save(dir: &Path, m: &Manifest) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(backup::MANIFEST), serde_json::to_vec(m).unwrap()).unwrap();
}

#[test]
fn connection_preserves_password_bytes_and_removes_them_from_arguments() {
    for (password, decoded) in [
        ("a+b", "a+b"),
        ("a&b=c", "a&b=c"),
        ("a%2Bb%26c%3Dd", "a+b&c=d"),
        ("%E2%82%AC%252B", "€%2B"),
        ("%20a%20", " a "),
    ] {
        let url = format!("postgres://fixture:{password}@localhost:5432/test?sslmode=disable");
        let (args, env) = backup::pg_connection(&url).unwrap();
        assert_eq!(env, [("PGPASSWORD", decoded.to_owned())]);
        assert_eq!(
            args,
            ["--dbname=postgres://fixture@localhost:5432/test?sslmode=disable"]
        );
    }
    let (_, env) = backup::pg_connection("postgres://fixture@localhost/test").unwrap();
    assert!(env.is_empty());
    assert!(backup::pg_connection("not a URL").is_err());
}

#[tokio::test]
async fn verify_records_missing_and_corrupt_parts_without_overwriting_initial_check() {
    let tmp = tempfile::tempdir().unwrap();
    let mut m = manifest("20260101T000000Z", true);
    m.files = Some(vec![Part {
        file: "files-1.tar.gz".into(),
        kind: None,
        bytes: 4,
        sha256: "wrong-checksum".into(),
        root: Some(tmp.path().join("files").display().to_string()),
    }]);
    save(tmp.path(), &m);
    std::fs::write(tmp.path().join("files-1.tar.gz"), b"junk").unwrap();
    let check = backup::verify(tmp.path(), false).await.unwrap();
    assert!(!check.ok);
    assert_eq!(
        check.problems,
        [
            "database.dump is missing",
            "files-1.tar.gz does not match its checksum"
        ]
    );
    let after: Manifest =
        serde_json::from_slice(&std::fs::read(tmp.path().join(backup::MANIFEST)).unwrap()).unwrap();
    assert_eq!(after.verified, m.verified);
    assert_eq!(after.rechecked, Some(check));
    assert!(!tmp.path().join("manifest.json.tmp").exists());
}

#[tokio::test]
async fn pglite_check_fails_explicitly_even_when_checksum_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let mut m = manifest("20260101T000000Z", false);
    m.database.kind = Some("pglite".into());
    save(tmp.path(), &m);
    std::fs::write(tmp.path().join("database.dump"), b"dump").unwrap();
    let check = backup::verify(tmp.path(), true).await.unwrap();
    assert!(!check.ok);
    assert_eq!(check.problems.len(), 1);
    assert!(check.problems[0].contains("octipus import-pglite"));
}

#[tokio::test]
async fn restore_rejects_invalid_archive_names_and_relative_roots_before_writes() {
    let tmp = tempfile::tempdir().unwrap();
    for (name, root) in [
        ("../files-1.tar.gz", "/absolute"),
        ("/files-1.tar.gz", "/absolute"),
        ("files-.tar.gz", "/absolute"),
        ("files-1.tar.gz", "relative"),
        ("files-1.tar.gz", ""),
    ] {
        let mut m = manifest("20260101T000000Z", true);
        m.files = Some(vec![Part {
            file: name.into(),
            kind: None,
            bytes: 0,
            sha256: String::new(),
            root: Some(root.into()),
        }]);
        save(tmp.path(), &m);
        let target = tmp.path().join("restore-target");
        let opts = RestoreOpts {
            files: true,
            to: Some(target.clone()),
            ..Default::default()
        };
        let err = backup::restore(tmp.path(), &opts, None).await.unwrap_err();
        assert!(err.to_string().contains("unexpected files archive"));
        assert!(!target.exists());
    }
}

#[tokio::test]
async fn missing_or_malformed_manifest_never_creates_restore_target() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target");
    let opts = RestoreOpts {
        files: true,
        to: Some(target.clone()),
        ..Default::default()
    };
    assert!(backup::restore(tmp.path(), &opts, None).await.is_err());
    std::fs::write(tmp.path().join(backup::MANIFEST), b"{").unwrap();
    assert!(backup::verify(tmp.path(), false).await.is_err());
    assert!(backup::restore(tmp.path(), &opts, None).await.is_err());
    assert!(!target.exists());
}

#[test]
fn retention_zero_and_empty_roots_have_defined_results() {
    let tmp = tempfile::tempdir().unwrap();
    let now = DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    assert!(backup::prune(0, tmp.path(), now).unwrap().is_empty());
    for (id, ok) in [("20260101T000000Z", true), ("20260101T010000Z", false)] {
        save(&tmp.path().join(id), &manifest(id, ok));
    }
    let untouched = tmp.path().join("unrelated");
    std::fs::create_dir(&untouched).unwrap();
    assert_eq!(backup::prune(0, tmp.path(), now).unwrap().len(), 2);
    assert!(backup::list(tmp.path()).is_empty());
    assert!(untouched.exists());
}

#[test]
fn list_filters_incomplete_and_mismatched_manifests_and_benchmarks_reads() {
    let tmp = tempfile::tempdir().unwrap();
    for id in ["20260101T000000Z", "20260102T000000Z"] {
        save(&tmp.path().join(id), &manifest(id, true));
    }
    save(
        &tmp.path().join("20260103T000000Z"),
        &manifest("20260104T000000Z", true),
    );
    save(
        &tmp.path().join("20260105T000000Z.partial"),
        &manifest("20260105T000000Z", true),
    );
    assert!(backup::backup_dir(tmp.path(), "absent").is_err());
    assert_eq!(
        backup::backup_dir(tmp.path(), "20260101T000000Z").unwrap(),
        tmp.path().join("20260101T000000Z")
    );
    let started = Instant::now();
    for _ in 0..100 {
        let rows = backup::list(tmp.path());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "20260102T000000Z");
        assert_eq!(rows[1].id, "20260101T000000Z");
    }
    eprintln!("100 isolated backup listings: {:?}", started.elapsed());
}

/// Only `list`, `verify` and a files-only `restore` run without a database;
/// `--files --database`, `--database`, a full restore, `backup` (create) and
/// every other command still need one.
#[test]
fn only_directory_backup_commands_skip_the_database() {
    use octipus_cli::{BackupCommand, DbCommand};
    let restore = |files, database| DbCommand::Backup {
        command: Some(BackupCommand::Restore {
            backup: "b".into(),
            database,
            files,
            to: None,
            force: false,
        }),
    };
    let backup = |command| DbCommand::Backup { command };
    assert!(!backup(Some(BackupCommand::List)).needs_database());
    assert!(!backup(Some(BackupCommand::Verify { backup: "b".into() })).needs_database());
    assert!(!restore(true, false).needs_database());
    assert!(restore(true, true).needs_database());
    assert!(restore(false, true).needs_database());
    assert!(restore(false, false).needs_database());
    assert!(backup(None).needs_database());
    assert!(DbCommand::CheckEmbeddingDrift.needs_database());
}

#[tokio::test]
async fn files_only_restore_refuses_a_corrupt_archive_before_any_write() {
    let tmp = tempfile::tempdir().unwrap();
    let mut m = manifest("20260101T000000Z", true);
    m.files = Some(vec![Part {
        file: "files-1.tar.gz".into(),
        kind: None,
        bytes: 13,
        sha256: "0".repeat(64),
        root: Some("/srv/octipus-files".into()),
    }]);
    save(tmp.path(), &m);
    std::fs::write(tmp.path().join("database.dump"), b"dump").unwrap();
    std::fs::write(tmp.path().join("files-1.tar.gz"), b"not a tarball").unwrap();
    let target = tmp.path().join("restore-target");
    let opts = RestoreOpts {
        files: true,
        to: Some(target.clone()),
        ..Default::default()
    };
    let err = backup::restore(tmp.path(), &opts, None).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("did not pass its check"), "{msg}");
    assert!(msg.contains("files-1.tar.gz"), "{msg}");
    assert!(!target.exists());
}

#[tokio::test]
async fn files_only_restore_still_checks_the_database_dump() {
    let tmp = tempfile::tempdir().unwrap();
    let mut m = manifest("20260101T000000Z", true);
    m.files = Some(vec![Part {
        file: "files-1.tar.gz".into(),
        kind: None,
        bytes: 7,
        sha256: format!("{:x}", Sha256::digest(b"archive")),
        root: Some("/srv/octipus-files".into()),
    }]);
    save(tmp.path(), &m);
    std::fs::write(tmp.path().join("files-1.tar.gz"), b"archive").unwrap();
    let target = tmp.path().join("restore-target");
    let opts = RestoreOpts {
        files: true,
        to: Some(target.clone()),
        ..Default::default()
    };
    // Both missing and altered dumps invalidate the whole backup even when
    // no database connection or database restore was requested.
    for dump in [None, Some(b"changed".as_slice())] {
        if let Some(bytes) = dump {
            std::fs::write(tmp.path().join("database.dump"), bytes).unwrap();
        }
        let err = backup::restore(tmp.path(), &opts, None).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("did not pass its check"), "{msg}");
        assert!(msg.contains("database.dump"), "{msg}");
        assert!(!msg.contains("files-1.tar.gz"), "{msg}");
        assert!(!target.exists());
    }
}
