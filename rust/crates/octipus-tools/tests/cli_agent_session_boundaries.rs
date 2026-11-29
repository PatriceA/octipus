//! Session reuse boundaries and claim isolation for the CLI worker.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use octipus_tools::cli_agent::session_store::{
    claim_cli_session, cli_session_holder, release_cli_sessions, session_generation, usable_record,
};
use serde_json::{Value, json};

fn context() -> Value {
    json!({ "conversationGeneration": "g2", "clearedAt": "2001-01-01T00:00:01Z",
        "cliSessions": { "key": { "fingerprint": "fp", "generation": "g2",
            "lastUsedAt": "2001-01-01T00:00:02Z", "id": "vendor" } } })
}

#[test]
fn null_generation_falls_back_to_clear_marker_like_node() {
    let mut ctx = context();
    ctx["conversationGeneration"] = Value::Null;
    assert_eq!(session_generation(&ctx), "2001-01-01T00:00:01Z");
    ctx["cliSessions"]["key"]["generation"] = json!("2001-01-01T00:00:01Z");
    assert!(usable_record(&ctx, "key", "fp").is_some());
    ctx["conversationGeneration"] = json!("");
    assert_eq!(session_generation(&ctx), ""); // Empty is explicit, unlike null.
}

#[test]
fn reuse_requires_matching_fingerprint_generation_and_strictly_newer_cursor() {
    let ctx = context();
    assert_eq!(usable_record(&ctx, "key", "fp").unwrap()["id"], "vendor");
    assert!(usable_record(&ctx, "missing", "fp").is_none());
    assert!(usable_record(&ctx, "key", "changed").is_none());
    for generation in [Value::Null, json!("g1"), json!(2)] {
        let mut changed = ctx.clone();
        changed["cliSessions"]["key"]["generation"] = generation;
        assert!(usable_record(&changed, "key", "fp").is_none());
    }
    for last_used in [
        Value::Null,
        json!("2001-01-01T00:00:00Z"),
        json!("2001-01-01T00:00:01Z"),
    ] {
        let mut changed = ctx.clone();
        changed["cliSessions"]["key"]["lastUsedAt"] = last_used;
        assert!(usable_record(&changed, "key", "fp").is_none());
    }
}

#[test]
fn claims_are_reentrant_and_isolated_by_session_key_and_agent() {
    // Unique names keep these process-global claims isolated from other tests.
    let a = "qa-isolation-a";
    let b = "qa-isolation-b";
    assert!(claim_cli_session("qa-s1", "key", a));
    assert!(claim_cli_session("qa-s1", "key", a));
    assert!(!claim_cli_session("qa-s1", "key", b));
    assert!(claim_cli_session("qa-s2", "key", b));
    assert!(claim_cli_session("qa-s1", "other", b));
    release_cli_sessions("qa-unrelated");
    assert_eq!(cli_session_holder("qa-s1", "key").as_deref(), Some(a));
    release_cli_sessions(a);
    assert!(claim_cli_session("qa-s1", "key", b));
    release_cli_sessions(a); // Releasing twice cannot evict the new holder.
    assert_eq!(cli_session_holder("qa-s1", "key").as_deref(), Some(b));
    release_cli_sessions(b);
    for (session, key) in [("qa-s1", "key"), ("qa-s2", "key"), ("qa-s1", "other")] {
        assert!(cli_session_holder(session, key).is_none());
    }
}

#[test]
fn concurrent_claims_have_one_winner_until_release() {
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|n| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let agent = format!("qa-contention-{n}");
                barrier.wait();
                let won = claim_cli_session("qa-contended", "key", &agent);
                (agent, won)
            })
        })
        .collect();
    let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|(_, won)| *won).count(), 1);
    for (agent, _) in results {
        release_cli_sessions(&agent);
    }
    assert!(cli_session_holder("qa-contended", "key").is_none());
}
