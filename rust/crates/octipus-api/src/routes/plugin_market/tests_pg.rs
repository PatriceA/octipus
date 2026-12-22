//! The marketplace's database state on a real Postgres (Docker, label
//! `octipus-rust-test=1`, removed on drop): revocations and their state when
//! their signer is revoked, re-asserted by another key; listing pins (a
//! replaced version, pins of a revoked key dropped, a reset audited); the
//! index rollback guard; keys.json versions only moving forward.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::collections::{HashMap, HashSet};

use octipus_plugins::marketplace::IndexEntry;
use octipus_plugins::marketplace::keys::KeysFile;
use serde_json::json;

use super::index::{accept_index_time, check_pins, pin_listings, reset_pin};
use super::trust::{
    Plugins, RevSource, RevocationInput, accept_version, list_revocations, package_revocation,
    record_revocations, revoked_key_ids,
};

const ADMIN: &str = "11111111-1111-4111-8111-111111111111";
const URL: &str = "https://plugins.example.test/index.json";

fn plugins() -> Plugins {
    Plugins::from_map(&HashMap::new())
}

fn pkg(name: &str, version: &str) -> RevocationInput {
    RevocationInput::Package {
        name: name.into(),
        version: version.into(),
        reason: "bad".into(),
    }
}

fn src(by: &str) -> RevSource<'_> {
    RevSource {
        registry_url: URL,
        signed_by_key: by,
        generated_at: 1_700_000_000_000,
    }
}

fn entry(name: &str, version: &str, hash: &str) -> IndexEntry {
    IndexEntry {
        registry: "r".into(),
        name: name.into(),
        version: version.into(),
        content_hash: Some(hash.into()),
        ..IndexEntry::default()
    }
}

#[tokio::test]
async fn marketplace_state_in_the_database() {
    let (pg, _url, db) = common::start_pg().await;
    sqlx::query(
        "INSERT INTO users (id, username, email) VALUES ($1::uuid, 'admin', 'admin@example.test')",
    )
    .bind(ADMIN)
    .execute(&db)
    .await
    .unwrap();
    let p = plugins();

    // Revocations accumulate once; a revoked signer suspends its package revocations.
    let added = record_revocations(
        &db,
        &p,
        &[pkg("a", "1.0.0"), pkg("a", "1.0.0")],
        &src("ed25519:k1"),
    )
    .await
    .unwrap();
    assert_eq!(added.len(), 1);
    assert!(
        record_revocations(&db, &p, &[pkg("a", "1.0.0")], &src("ed25519:k1"))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        package_revocation(&db, &p, "a", "1.0.0")
            .await
            .unwrap()
            .map(|r| r.reason),
        Some("bad".into())
    );
    let key = RevocationInput::Key {
        key_id: "ed25519:k1".into(),
        reason: "leaked".into(),
    };
    record_revocations(&db, &p, &[key], &src("ed25519:root"))
        .await
        .unwrap();
    assert_eq!(
        revoked_key_ids(&db, &p).await.unwrap(),
        vec!["ed25519:k1".to_owned()]
    );
    assert!(
        package_revocation(&db, &p, "a", "1.0.0")
            .await
            .unwrap()
            .is_none(),
        "signer revoked since"
    );
    let listed = list_revocations(&db, &p).await.unwrap();
    let row = listed.iter().find(|r| r["kind"] == "package").unwrap();
    assert_eq!(
        (row["enforced"].clone(), row["signerRevoked"].clone()),
        (json!(false), json!(true))
    );
    // A trusted key re-asserts it.
    let again = record_revocations(&db, &p, &[pkg("a", "1.0.0")], &src("ed25519:k2"))
        .await
        .unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].signed_by_key, "ed25519:k2");
    assert!(
        package_revocation(&db, &p, "a", "1.0.0")
            .await
            .unwrap()
            .is_some()
    );

    // Pins: first listing pinned; other content refused; a revoked key's pins dropped.
    let h1 = format!("sha256:{}", "1".repeat(64));
    let h2 = format!("sha256:{}", "2".repeat(64));
    pin_listings(&db, URL, &[entry("x", "1.0.0", &h1)], Some("ed25519:k9"))
        .await
        .unwrap();
    let (changed, dropped) = check_pins(&db, URL, &[entry("x", "1.0.0", &h2)], &HashSet::new())
        .await
        .unwrap();
    assert_eq!(changed.len(), 1);
    assert!(dropped.is_empty());
    let revoked: HashSet<String> = ["ed25519:k9".to_owned()].into();
    let (changed, dropped) = check_pins(&db, URL, &[entry("x", "1.0.0", &h2)], &revoked)
        .await
        .unwrap();
    assert!(changed.is_empty());
    assert_eq!(dropped.len(), 1);
    pin_listings(&db, URL, &[entry("x", "1.0.0", &h2)], None)
        .await
        .unwrap();
    assert_eq!(
        reset_pin(&db, URL, "x", "1.0.0", ADMIN, "republished")
            .await
            .unwrap(),
        Some(h2)
    );
    assert_eq!(
        reset_pin(&db, URL, "x", "1.0.0", ADMIN, "again")
            .await
            .unwrap(),
        None
    );
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE details->>'op' = 'listing_pin_reset'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(n, 1);

    // The rollback guard.
    let t = 1_700_000_000_000;
    let none: Vec<String> = Vec::new();
    assert!(
        accept_index_time(&db, URL, t, "sha256:a", "ed25519:k2", &none)
            .await
            .unwrap()
            .is_ok()
    );
    assert!(
        accept_index_time(&db, URL, t, "sha256:a", "ed25519:k2", &none)
            .await
            .unwrap()
            .is_ok(),
        "the same index again"
    );
    let same = accept_index_time(&db, URL, t, "sha256:b", "ed25519:k2", &none)
        .await
        .unwrap()
        .unwrap_err();
    assert!(same.contains("same generatedAt"), "{same}");
    let older = accept_index_time(&db, URL, t - 1000, "sha256:c", "ed25519:k2", &none)
        .await
        .unwrap()
        .unwrap_err();
    assert!(older.contains("a rollback"), "{older}");
    let distrusted = vec!["ed25519:k2".to_owned()];
    assert!(
        accept_index_time(&db, URL, t - 1000, "sha256:c", "ed25519:k3", &distrusted)
            .await
            .unwrap()
            .is_ok()
    );
    let future = chrono::Utc::now().timestamp_millis() + 2 * 86_400_000;
    assert!(
        accept_index_time(&db, URL, future, "sha256:d", "ed25519:k3", &none)
            .await
            .unwrap()
            .is_err()
    );

    // keys.json versions move forward; the endorsed keys accumulate.
    let file = |version, keys: &[&str]| KeysFile {
        version,
        generated_at: t,
        expires: t + 1,
        signing_keys: keys
            .iter()
            .map(|k| ((*k).to_owned(), String::new(), None))
            .collect(),
        revoked_keys: Vec::new(),
    };
    let ok = accept_version(&db, URL, &file(1, &["k1"]), b"v1", "sig", "root", &none)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ok, vec!["k1".to_owned()]);
    let other = accept_version(
        &db,
        URL,
        &file(1, &["k1"]),
        b"v1-other",
        "sig",
        "root",
        &none,
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(other.contains("other content"), "{other}");
    let next = accept_version(&db, URL, &file(2, &["k2"]), b"v2", "sig", "root", &none)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        next.iter().collect::<HashSet<_>>(),
        HashSet::from([&"k1".to_owned(), &"k2".to_owned()])
    );
    let back = accept_version(&db, URL, &file(1, &["k1"]), b"v1", "sig", "root", &none)
        .await
        .unwrap()
        .unwrap_err();
    assert!(back.contains("not newer"), "{back}");

    db.close().await;
    drop(pg);
}
