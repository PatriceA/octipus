//! The maintenance subcommands on a throwaway Postgres migrated with the
//! repository's migrations, against the saved results of the Node scripts
//! they replace on the same rows.
//!
//! - `rotate-vault-keys` then `rotate-master-key`: per row key version and
//!   plaintext after each step. The rows Node itself encrypted are saved too
//!   and still open, so a database it left stays readable.
//! - `backfill-topic-roles` and `check-embedding-drift`: printed report and
//!   resulting rows.
//! - `backup` (Rust alone): the manifest has the shape the old backend wrote
//!   (`fixtures/backup-manifest.json`), so its backups stay readable; a
//!   tampered archive fails the check, and a restore loads the vault and the
//!   files back.
//!
//! Needs Docker, `pg_dump`/`pg_restore` and `tar`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use octipus_cli::backup;
use octipus_cli::vault_rotation::{self, RotateArgs};
use octipus_security::crypto::{Key, encrypt};
use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use serde_json::json;
use sqlx::PgPool;

const OLD: &str = "old-master-key-0123456789abcdef-old";
const NEW: &str = "new-master-key-0123456789abcdef-new";
const TEST_KEY: &str = "test-only-master-key-0123456789abcdef";

async fn start() -> (common::Pg, PgPool) {
    let pg = common::Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let dir = common::repo_root().join(octipus_db::MIGRATIONS_DIR);
    let migrations = octipus_db::read_migrations(&dir).unwrap();
    let mut conn = pool.acquire().await.unwrap();
    octipus_db::migrate(&mut conn, &migrations).await.unwrap();
    drop(conn);
    (pg, pool)
}

/// Key-version-1 ciphertext (PBKDF2 key of the master key).
fn v1(master: &str, plain: &str) -> VaultCiphertext {
    let mut k = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(master.as_bytes(), b"assistant-vault-v1", 100_000, &mut k);
    let e = encrypt(plain, &Key::from_bytes(k)).unwrap();
    VaultCiphertext {
        encrypted_value: e.ciphertext,
        encryption_iv: e.iv,
        encryption_auth_tag: e.auth_tag,
        key_version: 1,
    }
}

async fn insert_vault(
    db: &PgPool,
    id: &str,
    user: &str,
    scope: &str,
    ct: &VaultCiphertext,
    active: bool,
) {
    sqlx::query(
        "INSERT INTO vault (id, user_id, scope, name, credential_type, encrypted_value, encryption_iv,
                            encryption_auth_tag, key_version, is_active)
         VALUES ($1::uuid, $2, $3::vault_scope, $1, 'api_key', $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(user)
    .bind(scope)
    .bind(&ct.encrypted_value)
    .bind(&ct.encryption_iv)
    .bind(&ct.encryption_auth_tag)
    .bind(ct.key_version)
    .bind(active)
    .execute(db)
    .await
    .unwrap();
}

/// A vault row: id, user, scope, key version, value, IV, tag.
type Row = (String, String, String, i32, String, String, String);

async fn vault_rows(db: &PgPool) -> Vec<Row> {
    sqlx::query_as(
        "SELECT id::text, user_id, scope::text, key_version, encrypted_value, encryption_iv, encryption_auth_tag FROM vault ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// `id → (key_version, plaintext under master)` with Rust's `decryptRow`.
fn opened(rows: Vec<Row>, master: &str) -> BTreeMap<String, (i32, Option<String>)> {
    let keys = VaultKeys::new(master).unwrap();
    rows.into_iter()
        .map(|(id, user, scope, kv, v, iv, tag)| {
            let row = VaultKeyRow {
                scope: &scope,
                user_id: &user,
                workspace_id: None,
            };
            let ct = VaultCiphertext {
                encrypted_value: v,
                encryption_iv: iv,
                encryption_auth_tag: tag,
                key_version: kv,
            };
            let plain = keys.decrypt_row(row, &ct).ok().map(|d| d.plaintext);
            (id, (kv, plain))
        })
        .collect()
}

async fn state(url: &str, master: &str) -> BTreeMap<String, (i32, Option<String>)> {
    let db = PgPool::connect(url).await.unwrap();
    let rows = vault_rows(&db).await;
    db.close().await;
    opened(rows, master)
}

#[tokio::test]
async fn key_rotation_matches_node_and_opens_what_node_encrypted() {
    let (pg, db) = start().await;
    let old = VaultKeys::new(OLD).unwrap();
    let new = VaultKeys::new(NEW).unwrap();
    let row = |user: &'static str, scope: &'static str| VaultKeyRow {
        scope,
        user_id: user,
        workspace_id: None,
    };
    let ids = [
        "00000000-0000-4000-8000-00000000000a",
        "00000000-0000-4000-8000-00000000000b",
        "00000000-0000-4000-8000-00000000000c",
        "00000000-0000-4000-8000-00000000000d",
        "00000000-0000-4000-8000-00000000000e",
        "00000000-0000-4000-8000-00000000000f",
    ];
    insert_vault(
        &db,
        ids[0],
        "u1",
        "user",
        &old.encrypt_for_row(row("u1", "user"), "alpha").unwrap(),
        true,
    )
    .await;
    insert_vault(
        &db,
        ids[1],
        "sys",
        "system",
        &old.encrypt_for_row(row("sys", "system"), "beta").unwrap(),
        true,
    )
    .await;
    // Untrimmed: the version upgrade trims (`encryptForRow`).
    insert_vault(&db, ids[2], "u2", "user", &v1(OLD, " gamma "), true).await;
    let mut garbage = old.encrypt_for_row(row("u1", "user"), "x").unwrap();
    garbage.encryption_auth_tag = "AAAAAAAAAAAAAAAAAAAAAA==".into();
    insert_vault(&db, ids[3], "u1", "user", &garbage, true).await;
    insert_vault(
        &db,
        ids[4],
        "u1",
        "user",
        &old.encrypt_for_row(row("u1", "user"), "delta").unwrap(),
        false,
    )
    .await;
    insert_vault(
        &db,
        ids[5],
        "u3",
        "user",
        &new.encrypt_for_row(row("u3", "user"), "eps").unwrap(),
        true,
    )
    .await;
    let args = RotateArgs {
        dry_run: false,
        batch: 2,
    };

    // Version 1 → 2 under the old key.
    let env: HashMap<String, String> = [("MASTER_KEY".to_owned(), OLD.to_owned())].into();
    let counts = vault_rotation::rotate_vault_keys(&db, &env, &args)
        .await
        .unwrap();
    assert_eq!((counts.rotated, counts.failed), (1, 0));
    let rust_a = state(&pg.url, OLD).await;
    assert_eq!(
        json!(rust_a),
        saved::saved("maintenance", "after rotate-vault-keys")
    );
    assert_eq!(rust_a[ids[2]], (2, Some("gamma".into())));

    // Dry run writes nothing.
    let env: HashMap<String, String> = [
        ("OLD_MASTER_KEY".to_owned(), OLD.to_owned()),
        ("NEW_MASTER_KEY".to_owned(), NEW.to_owned()),
    ]
    .into();
    let dry = RotateArgs {
        dry_run: true,
        batch: 100,
    };
    vault_rotation::rotate_master_key(&db, &env, &dry)
        .await
        .unwrap();
    assert_eq!(state(&pg.url, OLD).await, rust_a);

    // Old master key → new.
    let counts = vault_rotation::rotate_master_key(&db, &env, &args)
        .await
        .unwrap();
    assert_eq!((counts.rotated, counts.skipped, counts.failed), (3, 1, 1));
    let rust_b = state(&pg.url, NEW).await;
    assert_eq!(
        json!(rust_b),
        saved::saved("maintenance", "after rotate-master-key")
    );
    let expected: BTreeMap<String, Option<String>> = [
        (ids[0], Some("alpha")),
        (ids[1], Some("beta")),
        (ids[2], Some("gamma")),
        (ids[3], None),
        (ids[4], None),
        (ids[5], Some("eps")),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.map(str::to_owned)))
    .collect();
    let rust_plain: BTreeMap<_, _> = rust_b
        .iter()
        .map(|(k, v)| (k.clone(), v.1.clone()))
        .collect();
    assert_eq!(rust_plain, expected);
    // The rows as Node encrypted them open the same.
    let node_rows: Vec<Row> = serde_json::from_value(saved::saved("vault-rows", "rows")).unwrap();
    assert_eq!(opened(node_rows, NEW), rust_b);

    // A rerun (resume after an interrupted run) rewrites nothing: rows
    // already under the new key are skipped, the undecryptable row stays
    // failed, the inactive row stays out.
    // Plaintext equality alone would miss re-encryption or timestamp writes.
    let snapshot_sql = "SELECT jsonb_agg(to_jsonb(v) ORDER BY id)::text FROM vault v";
    let before: String = sqlx::query_scalar(snapshot_sql)
        .fetch_one(&db)
        .await
        .unwrap();
    let counts = vault_rotation::rotate_master_key(&db, &env, &args)
        .await
        .unwrap();
    assert_eq!((counts.rotated, counts.skipped, counts.failed), (0, 4, 1));
    assert_eq!(state(&pg.url, NEW).await, rust_b);
    let after: String = sqlx::query_scalar(snapshot_sql)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "rerun must preserve every stored vault field"
    );

    // Identical keys are refused, as Node.
    let same: HashMap<String, String> = [
        ("OLD_MASTER_KEY".to_owned(), NEW.to_owned()),
        ("NEW_MASTER_KEY".to_owned(), NEW.to_owned()),
    ]
    .into();
    let err = vault_rotation::rotate_master_key(&db, &same, &args)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("identical"));
    db.close().await;
}

#[tokio::test]
async fn topic_roles_and_drift_match_node() {
    let (_pg, db) = start().await;
    for (name, prio, topics, roles) in [
        ("m1", 5, "{chat,coding}", "{}"),
        ("m2", 5, "{chat}", r#"{"chat":"primary"}"#),
        ("M0", 1, "{vision}", r#"{"vision":"primary"}"#),
        ("m3", 9, "{coding,research}", r#"{"coding":"backup"}"#),
    ] {
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, priority, topics, topic_roles)
             VALUES ($1, 'openai', $1, $2, $3::text[], $4::jsonb)",
        )
        .bind(name)
        .bind(prio)
        .bind(topics)
        .bind(roles)
        .execute(&db)
        .await
        .unwrap();
    }
    let user: String =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('drift') RETURNING id::text")
            .fetch_one(&db)
            .await
            .unwrap();
    for version in ["a/2", "a/2", "b/2"] {
        sqlx::query(
            "INSERT INTO memories (user_id, fact_type, content, embedding, embedding_version)
             VALUES ($1::uuid, 'fact', 'x', '[0.1,0.2]'::vector, $2)",
        )
        .bind(&user)
        .bind(version)
        .execute(&db)
        .await
        .unwrap();
    }
    let rust = octipus_cli::embeddings::backfill_topic_roles(&db)
        .await
        .unwrap();
    let report = |s: &str| -> String {
        s.lines()
            .filter(|l| l.starts_with("  ") || l.starts_with("Backfill") || l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(rust.contains("3 updated, 1 unchanged"), "{rust}");
    let roles: Vec<(String, String)> =
        sqlx::query_as("SELECT name, topic_roles::text FROM model_config ORDER BY name")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(
        json!({ "report": report(&rust), "roles": roles }),
        saved::saved("maintenance", "backfill-topic-roles")
    );

    let (report_rs, drifted) = octipus_cli::embeddings::check_embedding_drift(&db)
        .await
        .unwrap();
    assert!(drifted);
    assert_eq!(
        json!({ "code": i32::from(drifted), "stdout": report_rs }),
        saved::saved("maintenance", "check-embedding-drift")
    );
    db.close().await;
}

fn manifest(dir: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join(backup::MANIFEST)).unwrap()).unwrap()
}

/// The manifest without what differs between two runs.
fn shape(mut m: serde_json::Value) -> serde_json::Value {
    for k in ["id", "createdAt", "octipusVersion"] {
        m[k] = serde_json::Value::Null;
    }
    for k in ["sha256", "bytes"] {
        m["database"][k] = serde_json::Value::Null;
        for part in m["files"].as_array_mut().unwrap() {
            part[k] = serde_json::Value::Null;
        }
    }
    m["verified"]["at"] = serde_json::Value::Null;
    m
}

#[tokio::test]
async fn backup_verifies_lists_and_restores() {
    let (pg, db) = start().await;
    let keys = VaultKeys::new(TEST_KEY).unwrap();
    let row = VaultKeyRow {
        scope: "user",
        user_id: "u1",
        workspace_id: None,
    };
    insert_vault(
        &db,
        "00000000-0000-4000-8000-0000000000a1",
        "u1",
        "user",
        &keys.encrypt_for_row(row, "kept").unwrap(),
        true,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let (root, ws) = (tmp.path().join("backups"), tmp.path().join("ws"));
    std::fs::create_dir_all(ws.join("documents")).unwrap();
    std::fs::write(ws.join("documents/a.txt"), "hello").unwrap();
    let vars = [
        ("BACKUP_PATH", root.to_str().unwrap()),
        ("WORKSPACE_PATH", ws.to_str().unwrap()),
        (
            "DOCUMENTS_PATH",
            ws.join("documents").to_str().unwrap().to_owned().leak() as &str,
        ),
        ("HOME", tmp.path().to_str().unwrap()),
        (
            "DATA_DIR",
            tmp.path().join("data").to_str().unwrap().to_owned().leak() as &str,
        ),
    ];
    let env: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();

    let settings = backup::Settings::from_env(&env, false);
    let at = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
        .unwrap()
        .to_utc();
    let status = backup::run_backup(&db, &pg.url, &keys, &settings, at).await;
    assert!(status.ok, "{status:?}");
    let rust_dir = root.join("20200101T000000Z");
    let recorded =
        include_str!("fixtures/backup-manifest.json").replace("<WS>", ws.to_str().unwrap());
    assert_eq!(
        shape(manifest(&rust_dir)),
        serde_json::from_str::<serde_json::Value>(&recorded).unwrap()
    );
    assert_eq!(
        manifest(&rust_dir)["vault"],
        serde_json::json!({ "rows": 1, "keyChecked": true })
    );

    assert!(backup::verify(&rust_dir, false).await.unwrap().ok);
    assert_eq!(manifest(&rust_dir)["rechecked"]["ok"], true);

    let listed = backup::list(&root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "20200101T000000Z");

    // A tampered archive fails the check.
    let tampered = tmp.path().join("tampered");
    std::fs::create_dir(&tampered).unwrap();
    for e in std::fs::read_dir(&rust_dir).unwrap().flatten() {
        std::fs::copy(e.path(), tampered.join(e.file_name())).unwrap();
    }
    std::fs::write(tampered.join("files-1.tar.gz"), "junk").unwrap();
    let check = backup::verify(&tampered, false).await.unwrap();
    assert_eq!(
        check.problems,
        ["files-1.tar.gz does not match its checksum"]
    );

    // Restore the backup: the database into an empty one, the files elsewhere.
    db.close().await;
    common::docker(&[
        "exec",
        &pg.name,
        "psql",
        "-U",
        "postgres",
        "-c",
        "CREATE DATABASE restored",
    ]);
    let restored_url = pg.url.replace("/octipus", "/restored");
    let no_force = backup::RestoreOpts {
        database: true,
        ..Default::default()
    };
    let err = backup::restore(&rust_dir, &no_force, Some(&restored_url))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("--force"));
    let opts = backup::RestoreOpts {
        database: true,
        force: true,
        ..Default::default()
    };
    backup::restore(&rust_dir, &opts, Some(&restored_url))
        .await
        .unwrap();
    assert_eq!(
        state(&restored_url, TEST_KEY).await["00000000-0000-4000-8000-0000000000a1"],
        (2, Some("kept".into()))
    );
    let to = tmp.path().join("files-out");
    let opts = backup::RestoreOpts {
        files: true,
        to: Some(to.clone()),
        ..Default::default()
    };
    backup::restore(&rust_dir, &opts, None).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(to.join("1-ws/documents/a.txt")).unwrap(),
        "hello"
    );
    // Not into a non-empty directory.
    assert!(
        backup::restore(&rust_dir, &opts, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("is not empty")
    );
}
