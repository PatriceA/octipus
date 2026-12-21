//! Filesystem input boundaries, isolated from both repository state and Postgres.
use std::fs;

use octipus_db::{MigrateError, read_migrations};

#[test]
fn empty_journal_is_valid_but_missing_or_invalid_entries_are_not() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("meta")).unwrap();
    let journal = dir.path().join("meta/_journal.json");
    fs::write(&journal, r#"{"entries":[]}"#).unwrap();
    assert!(read_migrations(dir.path()).unwrap().is_empty());
    for input in [
        "",
        "null",
        "{}",
        r#"{"entries":null}"#,
        r#"{"entries":[{"tag":"one","when":1.5}]}"#,
        r#"{"entries":[{"tag":"one","when":9223372036854775808}]}"#,
        r#"{"entries":[{"tag":"one","when":"1"}]}"#,
    ] {
        fs::write(&journal, input).unwrap();
        assert!(
            matches!(
                read_migrations(dir.path()),
                Err(MigrateError::JournalParse { .. })
            ),
            "{input}"
        );
    }
}

#[test]
fn unreadable_sql_and_windows_path_escape_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("meta")).unwrap();
    let journal = dir.path().join("meta/_journal.json");
    fs::write(&journal, r#"{"entries":[{"tag":"one","when":1}]}"#).unwrap();
    // Invalid UTF-8 must fail loudly; lossy decoding would change SQL and hash.
    fs::write(dir.path().join("one.sql"), [0xff]).unwrap();
    assert!(matches!(
        read_migrations(dir.path()),
        Err(MigrateError::MissingFile { .. })
    ));
    fs::write(&journal, r#"{"entries":[{"tag":"..\\escape","when":1}]}"#).unwrap();
    assert!(matches!(
        read_migrations(dir.path()),
        Err(MigrateError::InvalidTag { .. })
    ));
}

#[test]
fn timestamp_extremes_and_file_bytes_are_preserved() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("meta")).unwrap();
    fs::write(
        dir.path().join("meta/_journal.json"),
        r#"{"entries":[
        {"tag":"one","when":-9223372036854775808},
        {"tag":"two","when":9223372036854775807}]}"#,
    )
    .unwrap();
    let sql = "-- Unicode: é\r\nSELECT 1;\r\n";
    fs::write(dir.path().join("one.sql"), sql).unwrap();
    fs::write(dir.path().join("two.sql"), "").unwrap();
    let migrations = read_migrations(dir.path()).unwrap();
    assert_eq!(migrations[0].when, i64::MIN);
    assert_eq!(migrations[1].when, i64::MAX);
    assert_eq!(migrations[0].sql.as_bytes(), sql.as_bytes());
    assert_eq!(migrations[1].sql, "");
}
