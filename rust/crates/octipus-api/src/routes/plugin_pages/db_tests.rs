//! The store, usage and draft SQL against Postgres.

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::setup::{SetupError, draft_get, draft_save};
use super::store::{self, StoreScope};
use crate::routes::plugin_host::tests::start_pg;

const ALICE: &str = "00000000-0000-4000-8000-0000000000a1";
const BOB: &str = "00000000-0000-4000-8000-0000000000b2";

async fn exec(db: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one database, one scenario
async fn store_usage_and_drafts_against_postgres() {
    let (_pg, db) = start_pg().await;
    exec(&db, &format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO plugin_packages (name, version, manifest, enabled) VALUES
           ('pg', '1.0.0', '{{\"store\": {{\"quotaBytes\": 1024}}}}', true),
           ('nostore', '1.0.0', '{{}}', true);"
    ))
    .await;
    let alice = StoreScope {
        pkg: "pg".into(),
        user_id: ALICE.into(),
        workspace_id: None,
    };

    // Versions: insert at 1, replace at 2, ifVersion 0 only when missing.
    let v = json!({"a": 1});
    assert_eq!(
        store::put(&db, &alice, "k/1", Some(&v), None, 1, 4)
            .await
            .unwrap()
            .unwrap()
            .0,
        1
    );
    assert_eq!(
        store::put(&db, &alice, "k/1", Some(&v), Some(1), 1, 4)
            .await
            .unwrap()
            .unwrap()
            .0,
        2
    );
    let conflict = store::put(&db, &alice, "k/1", Some(&v), Some(0), 1, 4)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        (conflict.status, conflict.code, conflict.current),
        (409, "version_conflict", Some(2))
    );
    assert_eq!(conflict.error, "The entry is at version 2, not 0");
    let (got, version, level) = store::get(&db, &alice, "k/1", 4).await.unwrap().unwrap();
    assert_eq!((got, version, level), (v.clone(), 2, 1));

    // Levels: an entry above the caller's cap is not there for it.
    assert!(
        store::put(&db, &alice, "secret", Some(&json!(1)), None, 3, 4)
            .await
            .unwrap()
            .is_ok()
    );
    assert_eq!(
        store::get(&db, &alice, "secret", 2)
            .await
            .unwrap()
            .unwrap_err()
            .code,
        "not_found"
    );
    assert_eq!(
        store::put(&db, &alice, "secret", Some(&json!(2)), None, 1, 2)
            .await
            .unwrap()
            .unwrap_err()
            .code,
        "not_found"
    );
    let (listed, lvl) = store::list_keys(&db, &alice, None, None, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(listed["keys"].as_array().unwrap().len(), 1);
    assert_eq!((listed["truncated"].clone(), lvl), (json!(false), 1));
    let (listed, _) = store::list_keys(&db, &alice, Some("k/"), Some(1.0), 4)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(listed["keys"][0]["key"], "k/1");
    // An overwrite keeps the higher level.
    store::put(&db, &alice, "secret", Some(&json!(3)), None, 1, 4)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store::get(&db, &alice, "secret", 4)
            .await
            .unwrap()
            .unwrap()
            .2,
        3
    );

    // Quota (1024 bytes incl. 128 overhead per entry), and no store at all.
    let big = json!("x".repeat(900));
    let refused = store::put(&db, &alice, "big", Some(&big), None, 1, 4)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!((refused.status, refused.code), (413, "quota"));
    let nostore = StoreScope {
        pkg: "nostore".into(),
        ..alice.clone()
    };
    assert_eq!(
        store::put(&db, &nostore, "a", Some(&v), None, 1, 4)
            .await
            .unwrap()
            .unwrap_err()
            .code,
        "no_store"
    );

    // Running totals and usage views; another user and workspace stay apart.
    let bob = StoreScope {
        user_id: BOB.into(),
        ..alice.clone()
    };
    store::put(&db, &bob, "b", Some(&json!(true)), None, 1, 4)
        .await
        .unwrap()
        .unwrap();
    let (bytes, entries, by_user) = store::usage(&db, "pg", None).await.unwrap();
    assert_eq!(entries, 3);
    assert_eq!(by_user.len(), 2);
    assert_eq!(by_user[0]["userId"], ALICE);
    let (mine, mine_entries, _) = store::usage(&db, "pg", Some(BOB)).await.unwrap();
    assert_eq!(mine_entries, 1);
    assert!(mine < bytes);
    assert_eq!(store::usage_of_user(&db, ALICE).await.unwrap()["pg"].1, 2);

    // Delete one key, then "Delete my data".
    store::delete_key(&db, &alice, "k/1", 4)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store::delete_key(&db, &alice, "k/1", 4)
            .await
            .unwrap()
            .unwrap_err()
            .code,
        "not_found"
    );
    assert_eq!(
        store::delete_key(&db, &alice, "secret", 2)
            .await
            .unwrap()
            .unwrap_err()
            .code,
        "not_found"
    );
    let (n, _) = store::delete_user(&db, "pg", ALICE, None).await.unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        store::delete_user(&db, "no-such", ALICE, Some(None))
            .await
            .unwrap(),
        (0, 0)
    );
    assert_eq!(store::usage(&db, "pg", None).await.unwrap().1, 1);
    assert_eq!(store::read_level_of(&db, "pg", ALICE).await.unwrap(), 1);
    exec(
        &db,
        &format!("INSERT INTO kv_store (key, value) VALUES ('plugin-read-level:pg:{ALICE}', '3')"),
    )
    .await;
    assert_eq!(store::read_level_of(&db, "pg", ALICE).await.unwrap(), 3);

    // Setup drafts: saved at revision+1, a stale revision refused, an expired one replaced.
    let h = format!("sha256:{}", "0".repeat(64));
    let mut settings = Map::new();
    settings.insert("a".into(), json!("x"));
    assert_eq!(draft_get(&db, ALICE, None, "pg").await.unwrap(), None);
    let d = draft_save(&db, ALICE, None, "pg", (&settings, &h, "configure"), 0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d["revision"], 1);
    assert_eq!(
        draft_get(&db, ALICE, None, "pg").await.unwrap().unwrap()["settings"]["a"],
        "x"
    );
    let stale = draft_save(&db, ALICE, None, "pg", (&settings, &h, "review"), 0)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        stale,
        SetupError::Other("Setup changed in another window. Reload before saving.".into())
    );
    assert_eq!(
        draft_save(&db, ALICE, None, "pg", (&settings, &h, "review"), 1)
            .await
            .unwrap()
            .unwrap()["revision"],
        2
    );
    assert_eq!(draft_get(&db, ALICE, Some(BOB), "pg").await.unwrap(), None);
    exec(
        &db,
        "UPDATE kv_store SET expires_at = now() - interval '1 day' WHERE key LIKE 'plugin-setup:%'",
    )
    .await;
    assert_eq!(draft_get(&db, ALICE, None, "pg").await.unwrap(), None);
    assert_eq!(
        draft_save(&db, ALICE, None, "pg", (&settings, &h, "configure"), 0)
            .await
            .unwrap()
            .unwrap()["revision"],
        1
    );

    // Setup resources: personal (`user`) and this workspace's API connections only.
    let ws = "cccccccc-0000-4000-8000-00000000000c";
    exec(&db, &format!(
        "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES ('{ws}', '{ALICE}', 'w', 'W', 'w', 'personal');
         INSERT INTO vault (user_id, scope, workspace_id, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, metadata, is_active)
         SELECT '{ALICE}', s::vault_scope, w, n, 'api_key', 'x', 'x', 'x', jsonb_build_object('apiConnection', jsonb_build_object('id', n)), true
         FROM (VALUES ('user', NULL::uuid, 'mine'), ('workspace', '{ws}'::uuid, 'team'), ('workspace', NULL::uuid, 'other')) t(s, w, n);"
    ))
    .await;
    // Sorted: rows from one INSERT share `created_at`.
    let ids = |rows: Vec<String>| -> Vec<String> {
        let mut ids: Vec<String> = rows
            .iter()
            .map(|r| {
                serde_json::from_str::<Value>(r).unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(
        ids(super::setup::vault_api_connections(&db, ALICE, None)
            .await
            .unwrap()),
        ["mine"]
    );
    assert_eq!(
        ids(super::setup::vault_api_connections(&db, ALICE, Some(ws))
            .await
            .unwrap()),
        ["mine", "team"]
    );

    db.close().await;
}
