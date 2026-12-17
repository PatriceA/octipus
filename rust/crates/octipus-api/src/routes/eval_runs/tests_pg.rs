//! The committed decision set against a migrated Postgres: the native run
//! matches its baseline and leaves nothing behind.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use serde_json::Value;

use super::decisions;

#[tokio::test]
async fn companion_authority_matches_its_baseline_and_rolls_back() {
    let (pg, url, db) = common::start_pg().await;
    let root = common::repo();
    let text =
        std::fs::read_to_string(root.join("eval/decisions/companion-authority.yaml")).unwrap();
    let baseline: Value = serde_json::from_str(
        &std::fs::read_to_string(
            root.join("eval/results/decisions/companion-authority.baseline.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let set = decisions::parse_set(&text).unwrap();

    let scratch = decisions::scratch_pool(&url).await.unwrap();
    let (report, outcomes) = decisions::run_set(&scratch, &set, &text).await.unwrap();
    scratch.close().await;

    let comparison = decisions::compare(&baseline, &report);
    let text = decisions::format(&report, &outcomes, Some(&comparison));
    assert_eq!(comparison["regressions"], serde_json::json!([]), "{text}");
    assert_eq!(report["summary"], baseline["summary"], "{text}");
    assert!(!decisions::fails(&report["summary"], Some(&comparison)));

    // Nothing the cases wrote outlives the run.
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM users WHERE username LIKE 'decisions-%')
              + (SELECT count(*) FROM sessions WHERE title LIKE 'decision:%')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(left, 0);
    db.close().await;
    drop(pg);
}
