//! Differential tests of the maintenance subcommands against the Node
//! scripts they replace, each on a throwaway Postgres migrated with the
//! repository's migrations: the seeded database is copied (`CREATE
//! DATABASE … TEMPLATE`), Node runs on the copy, Rust on the original, and
//! the results are compared.
//!
//! - `rotate-vault-keys` then `rotate-master-key`: per row key version and
//!   plaintext equal after each step; after the master-key rotation every
//!   row decrypts the same under the new key in Node (`vault-peer.ts`) and
//!   Rust, on both databases.
//! - `backfill-topic-roles` and `check-embedding-drift`: printed report,
//!   exit code and resulting rows.
//! - `backup`: Node and Rust backups of the same database; each verifies
//!   the other's, `list` prints the same lines, and a Rust restore loads the
//!   vault and the files back.
//!
//! Needs Docker, `pg_dump`/`pg_restore`, `tar` and the repository's
//! `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Output;

use octipus_cli::backup;
use octipus_cli::vault_rotation::{self, RotateArgs};
use octipus_security::crypto::{Key, encrypt};
use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use sqlx::PgPool;

const OLD: &str = "old-master-key-0123456789abcdef-old";
const NEW: &str = "new-master-key-0123456789abcdef-new";
/// The key `common::node_command` gives Node.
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

/// Copy the (idle) database `octipus` to `name`; returns the copy's URL.
async fn copy_db(pg: &common::Pg, pool: PgPool, name: &str) -> (PgPool, String) {
    pool.close().await;
    common::docker(&[
        "exec",
        &pg.name,
        "psql",
        "-U",
        "postgres",
        "-c",
        &format!("CREATE DATABASE {name} TEMPLATE {}", common::DB),
    ]);
    let url = pg
        .url
        .replace(&format!("/{}", common::DB), &format!("/{name}"));
    (PgPool::connect(&pg.url).await.unwrap(), url)
}

fn node(url: &str, script: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = common::node_command(url, script);
    cmd.args(args).current_dir(common::repo_root());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    eprintln!(
        "node {}: {}\n{}",
        script.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn script(name: &str) -> std::path::PathBuf {
    common::repo_root().join("scripts").join(name)
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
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

/// `id → (key_version, plaintext under master)` with Rust's `decryptRow`.
async fn state(url: &str, master: &str) -> BTreeMap<String, (i32, Option<String>)> {
    let db = PgPool::connect(url).await.unwrap();
    let keys = VaultKeys::new(master).unwrap();
    let rows: Vec<(String, String, String, i32, String, String, String)> = sqlx::query_as(
        "SELECT id::text, user_id, scope::text, key_version, encrypted_value, encryption_iv, encryption_auth_tag FROM vault",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    db.close().await;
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

/// Node's `decryptRow` over every row of `url` under `master`.
fn node_state(url: &str, master: &str) -> BTreeMap<String, Option<String>> {
    let peer = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vault-peer.ts");
    let out = node(url, &peer, &[("MASTER_KEY", master)], &[]);
    assert!(out.status.success());
    serde_json::from_str(stdout(&out).lines().last().unwrap()).unwrap()
}

#[tokio::test]
async fn key_rotation_matches_node_and_both_decrypt() {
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
    let (db, node_url) = copy_db(&pg, db, "node_copy").await;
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
    let out = node(
        &node_url,
        &script("rotate-vault-keys.ts"),
        &[("MASTER_KEY", OLD)],
        &["--batch=2"],
    );
    assert_eq!(out.status.code(), Some(0));
    let rust_a = state(&pg.url, OLD).await;
    assert_eq!(rust_a, state(&node_url, OLD).await);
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
    let out = node(
        &node_url,
        &script("rotate-master-key.ts"),
        &[("OLD_MASTER_KEY", OLD), ("NEW_MASTER_KEY", NEW)],
        &["--batch=2"],
    );
    assert_eq!(out.status.code(), Some(0));
    let rust_b = state(&pg.url, NEW).await;
    assert_eq!(rust_b, state(&node_url, NEW).await);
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
    // Node reads what Rust rotated, and what it rotated itself, the same.
    assert_eq!(node_state(&pg.url, NEW), expected);
    assert_eq!(node_state(&node_url, NEW), expected);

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

    let node_db = PgPool::connect(&node_url).await.unwrap();
    let node_before: String = sqlx::query_scalar(snapshot_sql)
        .fetch_one(&node_db)
        .await
        .unwrap();
    let out = node(
        &node_url,
        &script("rotate-master-key.ts"),
        &[("OLD_MASTER_KEY", OLD), ("NEW_MASTER_KEY", NEW)],
        &["--batch=2"],
    );
    assert_eq!(out.status.code(), Some(0));
    let node_after: String = sqlx::query_scalar(snapshot_sql)
        .fetch_one(&node_db)
        .await
        .unwrap();
    assert_eq!(
        node_after, node_before,
        "Node rerun must preserve vault rows"
    );
    assert_eq!(node_state(&node_url, NEW), expected);
    node_db.close().await;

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
    let out = node(
        &node_url,
        &script("rotate-master-key.ts"),
        &[("OLD_MASTER_KEY", NEW), ("NEW_MASTER_KEY", NEW)],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    db.close().await;
}

#[tokio::test]
async fn topic_roles_and_drift_match_node() {
    let (pg, db) = start().await;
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
    let (db, node_url) = copy_db(&pg, db, "node_copy").await;

    let rust = octipus_cli::embeddings::backfill_topic_roles(&db)
        .await
        .unwrap();
    let out = node(&node_url, &script("backfill-topic-roles.ts"), &[], &[]);
    assert_eq!(out.status.code(), Some(0));
    let report = |s: &str| -> String {
        s.lines()
            .filter(|l| l.starts_with("  ") || l.starts_with("Backfill") || l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(report(&rust), report(&stdout(&out)));
    assert!(rust.contains("3 updated, 1 unchanged"), "{rust}");
    let roles = |url: String| async move {
        let p = PgPool::connect(&url).await.unwrap();
        let r: Vec<(String, String)> =
            sqlx::query_as("SELECT name, topic_roles::text FROM model_config ORDER BY name")
                .fetch_all(&p)
                .await
                .unwrap();
        p.close().await;
        r
    };
    assert_eq!(roles(pg.url.clone()).await, roles(node_url.clone()).await);

    let (report_rs, drifted) = octipus_cli::embeddings::check_embedding_drift(&db)
        .await
        .unwrap();
    let out = node(&node_url, &script("check-embedding-drift.ts"), &[], &[]);
    assert_eq!(out.status.code(), Some(i32::from(drifted)));
    assert!(drifted);
    assert_eq!(report_rs, stdout(&out));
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
async fn backups_cross_verify_and_restore() {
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

    let out = node(&pg.url, &script("backup.ts"), &vars, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    let node_id = backup::list(&root)[0].id.clone();

    let settings = backup::Settings::from_env(&env, false);
    let at = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
        .unwrap()
        .to_utc();
    let status = backup::run_backup(&db, &pg.url, &keys, &settings, at).await;
    assert!(status.ok, "{status:?}");
    let rust_dir = root.join("20200101T000000Z");
    let node_dir = root.join(&node_id);
    assert_eq!(shape(manifest(&rust_dir)), shape(manifest(&node_dir)));
    assert_eq!(
        manifest(&rust_dir)["vault"],
        serde_json::json!({ "rows": 1, "keyChecked": true })
    );

    // Each verifies the other's backup.
    assert!(backup::verify(&node_dir, false).await.unwrap().ok);
    let out = node(
        &pg.url,
        &script("backup.ts"),
        &vars,
        &["verify", rust_dir.to_str().unwrap()],
    );
    assert_eq!(
        (out.status.code(), stdout(&out).trim()),
        (Some(0), "The backup is good.")
    );
    assert_eq!(manifest(&rust_dir)["rechecked"]["ok"], true);

    // `list` prints the same lines.
    let out = node(&pg.url, &script("backup.ts"), &vars, &["list"]);
    let rust_list: Vec<String> = backup::list(&root).iter().map(backup::list_line).collect();
    assert_eq!(stdout(&out).trim_end(), rust_list.join("\n"));

    // A tampered archive fails both checks.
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
    let out = node(
        &pg.url,
        &script("backup.ts"),
        &vars,
        &["verify", tampered.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).contains("files-1.tar.gz does not match its checksum"));

    // Restore the Rust backup: the database into an empty one, the files elsewhere.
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
    let node_to = tmp.path().join("node-out");
    let out = node(
        &pg.url,
        &script("backup.ts"),
        &vars,
        &[
            "restore",
            &node_id,
            "--files",
            "--to",
            node_to.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(node_to.join("1-ws/documents/a.txt")).unwrap(),
        "hello"
    );
}
