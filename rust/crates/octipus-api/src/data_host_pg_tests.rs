//! The install's reserved secrets on a real Postgres (Docker, label
//! `octipus-rust-test=1`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use super::*;
use crate::pipeline::Native;

#[tokio::test]
async fn reserved_system_secrets_stay_with_the_install() {
    let (_pg, _url, db) = common::start_pg().await;
    let native = Native::new(
        db.clone(),
        [("MASTER_KEY".to_owned(), "k".repeat(40))].into(),
    );
    let keys = native.vault_keys().await.unwrap();
    crate::routes::settings::set_system_secret(&db, &keys, "relay_token", "tok", "d", &["system"])
        .await
        .unwrap()
        .unwrap();
    let host = VaultDataHost::new(db.clone(), Arc::clone(&keys));
    assert_eq!(
        host.get_for_agent("u", "a", "relay_token").await.unwrap(),
        None
    );
    assert_eq!(
        get_by_name(&db, &keys, "system", "relay_token")
            .await
            .unwrap(),
        None
    );
    let id: String = sqlx::query_scalar("SELECT id::text FROM vault WHERE name = 'relay_token'")
        .fetch_one(&db)
        .await
        .unwrap();
    let by_id = crate::routes::vault::get_by_id(&db, &keys, "system", &id)
        .await
        .unwrap();
    assert_eq!(by_id, None);
    let own = crate::routes::vault::install_secret(&db, &keys, "relay_token")
        .await
        .unwrap();
    assert_eq!(own.as_deref(), Some("tok"));
}
