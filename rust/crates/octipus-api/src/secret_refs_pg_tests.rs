//! References of vault entries on a real Postgres (Docker, label
//! `octipus-rust-test=1`), read by stand-ins for `op` and `bws`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::os::unix::fs::PermissionsExt as _;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use serde_json::json;

use super::*;
use crate::AppState;
use crate::pipeline::{Credential, Native, Principal, Reply, User};

const BIN: &str = "OCTIPUS_TEST_SECRET_TOOLS";
const ID: &str = "be8e0ad8-d545-4017-a55a-b02f014d4158";
/// Counts its calls beside itself, and refuses to run with this process's
/// environment or a used home folder.
const OP: &str = r#"#!/bin/sh
echo "$3" >> "$0.calls"
[ -z "$MASTER_KEY$CARGO_MANIFEST_DIR" ] && [ -z "$(ls -A "$HOME")" ] || { echo "[ERROR] not alone" >&2; exit 1; }
[ "$OP_SERVICE_ACCOUNT_TOKEN" = "ops_good" ] || { echo "[ERROR] bad token $OP_SERVICE_ACCOUNT_TOKEN" >&2; exit 1; }
[ "$1 $2 $3" = "read --no-newline op://Work/Weather API/key" ] || { echo "[ERROR] no such item" >&2; exit 1; }
printf 'wk-from-1password'
"#;
const BWS: &str = r#"#!/bin/sh
[ "$BWS_ACCESS_TOKEN $1 $2 $3" = "0.good secret get be8e0ad8-d545-4017-a55a-b02f014d4158" ] || exit 1
printf '{"object":"secret","key":"k","value":"wk-from-bitwarden"}'
"#;

fn principal(id: &str) -> Principal {
    Principal {
        user: Some(User {
            id: id.into(),
            username: "u".into(),
            is_admin: false,
            scopes: vec![],
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: None,
    }
}

/// Past the check that saving over the API makes.
async fn make_the_token_a_reference(db: &PgPool, keys: &VaultKeys, user: &str) {
    sqlx::query("UPDATE vault SET is_active = false WHERE name = 'OP_SERVICE_ACCOUNT_TOKEN'")
        .execute(db)
        .await
        .unwrap();
    vault::store(
        db,
        keys,
        vault::Owner {
            user,
            scope: "user",
            workspace: None,
        },
        "OP_SERVICE_ACCOUNT_TOKEN",
        "op://a/b/c",
        "api_key",
        None,
        [None, None, None],
        vault::Expiry::Unset,
    )
    .await
    .unwrap();
}

/// The tools are found on the path, which a running test must not change: this
/// starts [`scenario`] in a process of its own.
#[test]
fn references_are_read_with_the_owners_token() {
    let dir = tempfile::tempdir().unwrap();
    for (name, script) in [("op", OP), ("bws", BWS)] {
        let file = dir.path().join(name);
        std::fs::write(&file, script).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["secret_refs::pg_tests::scenario", "--exact", "--nocapture"])
        .env("PATH", path)
        .env(BIN, dir.path())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
}

#[tokio::test]
async fn scenario() {
    const ALICE: &str = "51515151-5151-4515-8515-000000000001";
    const BOB: &str = "51515151-5151-4515-8515-000000000002";
    const REFERENCE: &str = "op://Work/Weather API/key";
    let Some(bin) = std::env::var_os(BIN) else {
        return; // started by the test above
    };
    let calls = || {
        std::fs::read_to_string(std::path::Path::new(&bin).join("op.calls"))
            .map_or(0, |t| t.lines().count())
    };
    let (pg, _url, db) = common::start_pg().await;
    let native = Native::new(
        db.clone(),
        [("MASTER_KEY".to_owned(), "k".repeat(40))].into(),
    );
    let keys = native.vault_keys().await.unwrap();
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(native));
    let save = |user: &'static str, name: &'static str, value: &str| {
        let body = json!({ "name": name, "value": value, "credentialType": "api_key" });
        let state = Arc::clone(&state);
        async move {
            let body = Bytes::from(body.to_string());
            vault::create(State(state), Extension(principal(user)), body)
                .await
                .unwrap()
        }
    };
    let error = |r: &Reply| r.body()["error"].as_str().unwrap_or_default().to_owned();
    let read = |user: &'static str| vault::get_by_name(&db, &keys, user, "weather");

    // Without a token the reference is refused, and nothing is saved.
    let refused = save(ALICE, "weather", REFERENCE).await;
    assert!(
        error(&refused).contains("OP_SERVICE_ACCOUNT_TOKEN"),
        "{}",
        refused.body()
    );
    assert!(read(ALICE).await.unwrap().is_none());
    // The tool's own complaint is passed on, without the token.
    save(ALICE, "OP_SERVICE_ACCOUNT_TOKEN", "ops_wrong").await;
    let refused = error(&save(ALICE, "weather", REFERENCE).await);
    assert!(refused.contains("bad token [token]"), "{refused}");
    assert!(!refused.contains("ops_wrong"), "{refused}");

    save(ALICE, "OP_SERVICE_ACCOUNT_TOKEN", "ops_good").await;
    assert_eq!(error(&save(ALICE, "weather", REFERENCE).await), "");
    let before = calls();
    for _ in 0..3 {
        let value = read(ALICE).await.unwrap();
        assert_eq!(value.as_deref(), Some("wk-from-1password"));
    }
    assert_eq!(calls(), before + 1, "read once, then remembered");
    // Another account does not get at it with the same reference.
    let refused = error(&save(BOB, "weather", REFERENCE).await);
    assert!(refused.contains("OP_SERVICE_ACCOUNT_TOKEN"), "{refused}");
    // The value is hidden in what agents write.
    let masks = crate::routes::agents_views::MaskOnly::read(&state, ALICE, None)
        .await
        .unwrap();
    let mask = crate::routes::agents_views::MaskOnly::mask(&[&masks]);
    assert!(!mask("got wk-from-1password").contains("wk-from-1password"));

    // A token that is a reference itself is an error, not a wait for itself.
    make_the_token_a_reference(&db, &keys, ALICE).await;
    let refused = error(&save(ALICE, "other", REFERENCE).await);
    assert!(refused.contains("must be the token itself"), "{refused}");
    let stuck = vault::get_by_name(&db, &keys, ALICE, "OP_SERVICE_ACCOUNT_TOKEN");
    assert!(
        tokio::time::timeout(Duration::from_secs(10), stuck)
            .await
            .unwrap()
            .is_err()
    );

    // An entry whose reference broke is replaced by saving over it, or rotated.
    save(ALICE, "BWS_ACCESS_TOKEN", "0.good").await;
    let row = save(ALICE, "weather", &format!("bws://{ID}")).await;
    assert_eq!(error(&row), "");
    assert_eq!(
        read(ALICE).await.unwrap().as_deref(),
        Some("wk-from-bitwarden")
    );
    let id = row.body()["id"].as_str().unwrap().to_owned();
    let rotate = |value: &str| {
        let body = Bytes::from(json!({ "value": value }).to_string());
        vault::rotate(
            State(Arc::clone(&state)),
            Extension(principal(ALICE)),
            Path(id.clone()),
            body,
        )
    };
    let refused = error(&rotate("op://only/two").await.unwrap());
    assert!(refused.contains("op://vault/item/field"), "{refused}");
    rotate("wk-plain").await.unwrap();
    assert_eq!(read(ALICE).await.unwrap().as_deref(), Some("wk-plain"));

    db.close().await;
    drop(pg);
}
