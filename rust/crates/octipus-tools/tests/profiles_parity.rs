//! Profiles tool parity: the same calls run through Node's handlers
//! (tests/profiles-peer.ts, src/tools/profiles/index.ts) and through
//! [`octipus_tools::Profiles`], each against its own copy of one migrated and
//! seeded database. Answers and the resulting `profiles` and
//! `knowledge_links` rows must be equal, with fresh times masked and new ids
//! numbered by first appearance across answers and rows together, so a row
//! that points at the wrong new id differs (seeded times are kept, so the
//! millisecond cut of a `Date` is checked).
//! `fixtures/profiles.json` is Node's result, recorded with
//! `RECORD_PROFILES_FIXTURE=1`, so the check outlives src/.
//!
//! The deliberate fixes (known issues #23 caller scoping, #10 no SQL in
//! errors) are checked by `rust_fixes_node_defects`; the live test also
//! asserts that Node scopes by owner too (upstream #602) and still leaks the
//! query for a malformed id (#10).
//!
//! Needs Docker (label `octipus-rust-test=1`, removed on drop); the live
//! comparison also needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use octipus_tools::{Profiles, ToolContext, ToolGroup, call};
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const U3: &str = "33333333-3333-4333-8333-333333333333";
const P1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const P2: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2";
const P3: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3";
const P4: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4";
const ABSENT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa9";

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}'),
  ('33333333-3333-4333-8333-333333333333', 'u3', '{}');
INSERT INTO profiles (id, name, relationship, category, facts, user_id, is_user_profile, created_at, updated_at) VALUES
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1', 'Patrice', 'self', 'person',
   '[{"key": "city", "value": "Berlin", "source": "user told us", "learnedAt": "2020-01-01T00:00:00.000Z"}, {"key": "pet", "value": "cat"}]',
   '11111111-1111-4111-8111-111111111111', true, '2020-01-01 10:00:00.123456+00', '2020-01-01 10:00:00.123999+00'),
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2', 'Alan Turing', 'colleague', 'person', '[]',
   '11111111-1111-4111-8111-111111111111', false, '2020-01-02 10:00:00+00', '2020-01-02 10:00:00+00'),
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3', 'Alan Kay', 'friend', 'person', NULL,
   '22222222-2222-4222-8222-222222222222', NULL, '2020-01-03 10:00:00+00', '2020-01-03 10:00:00+00'),
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4', 'Alana', NULL, 'pet', '[]',
   '11111111-1111-4111-8111-111111111111', false, '2020-01-04 10:00:00+00', '2020-01-04 10:00:00+00');
INSERT INTO knowledge_links (id, user_id, from_type, from_id, to_ref, link_type, origin, confidence, created_at, updated_at) VALUES
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1', '11111111-1111-4111-8111-111111111111', 'note', 'cccccccc-cccc-4ccc-8ccc-cccccccccccc', 'grace-hopper', 'mentions', 'wikilink', 0.5, '2020-01-01', '2020-01-01'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2', '11111111-1111-4111-8111-111111111111', 'note', 'cccccccc-cccc-4ccc-8ccc-cccccccccccc', 'grace-hopper', 'tagged', 'wikilink', NULL, '2020-01-01', '2020-01-01'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb3', '22222222-2222-4222-8222-222222222222', 'note', 'cccccccc-cccc-4ccc-8ccc-cccccccccccc', 'grace-hopper', 'mentions', 'wikilink', NULL, '2020-01-01', '2020-01-01'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb4', '11111111-1111-4111-8111-111111111111', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc4', 'grace-hopper', 'mentions', 'agent', 0.7, '2020-01-01', '2020-01-01');
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/profiles.json")
}

fn op(user: &str, tool: &str, args: Value) -> Value {
    json!({ "ctx": { "userId": user }, "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    vec![
        op(U1, "list_profiles", json!({})),
        op(U3, "list_profiles", json!({})),
        op(U2, "list_profiles", json!({})),
        op(U1, "get_profile", json!({})),
        op(U1, "get_profile", json!({ "id": P1 })),
        op(U1, "get_profile", json!({ "id": ABSENT })),
        op(U1, "get_profile", json!({ "name": "ala" })),
        op(U1, "get_profile", json!({ "name": "zzz" })),
        op(U1, "get_profile", json!({ "id": "", "name": "Turing" })),
        op(U1, "get_profile", json!({ "name": "a_a" })),
        op(U1, "create_profile", json!({ "name": "Grace  Hopper" })),
        op(
            U1,
            "create_profile",
            json!({ "name": "Me", "is_user_profile": true }),
        ),
        op(U1, "create_profile", json!({})),
        op(
            U1,
            "create_profile",
            json!({ "name": "Acme", "category": "organization", "relationship": "vendor" }),
        ),
        op(
            U3,
            "create_profile",
            json!({ "name": "Self", "is_user_profile": true, "category": "" }),
        ),
        op(U1, "create_profile", json!({ "name": "!!!" })),
        op(U1, "update_profile", json!({ "id": P2 })),
        op(
            U1,
            "update_profile",
            json!({ "id": P2, "name": "Alan M. Turing", "category": "" }),
        ),
        op(U1, "update_profile", json!({ "id": ABSENT, "name": "x" })),
        op(
            U1,
            "add_fact",
            json!({ "id": P2, "key": "job", "value": "mathematician" }),
        ),
        op(
            U1,
            "add_fact",
            json!({ "id": P2, "key": "job", "value": "cryptanalyst", "source": "book" }),
        ),
        op(
            U1,
            "add_fact",
            json!({ "id": P1, "key": "city", "value": "Frankfurt" }),
        ),
        op(U1, "add_fact", json!({ "id": P1, "key": "x" })),
        op(
            U1,
            "add_fact",
            json!({ "id": ABSENT, "key": "k", "value": "v" }),
        ),
        op(U1, "remove_fact", json!({ "id": P1, "key": "pet" })),
        op(U1, "remove_fact", json!({ "id": P1, "key": "missing" })),
        op(U1, "search_profiles", json!({ "query": "crypt" })),
        op(U1, "search_profiles", json!({ "query": "ORGAN" })),
        op(U1, "search_profiles", json!({ "query": "nobody" })),
        op(U1, "delete_profile", json!({ "id": P4 })),
        op(U1, "delete_profile", json!({ "id": P4 })),
        op(U1, "list_profiles", json!({})),
        op(U2, "get_profile", json!({ "id": P3 })),
        op("system", "list_profiles", json!({})),
        op("", "search_profiles", json!({ "query": "a" })),
        op(U1, "nope", json!({})),
    ]
}

/// Calls where Rust deliberately differs from Node: `(op, Rust's answer)`.
fn fixed() -> Vec<(Value, Value)> {
    let missing = json!({ "result": { "error": "Profile not found." } });
    vec![
        (op(U2, "get_profile", json!({ "id": P1 })), missing.clone()),
        (
            op(U2, "update_profile", json!({ "id": P1, "name": "taken" })),
            missing.clone(),
        ),
        (
            op(
                U2,
                "add_fact",
                json!({ "id": P1, "key": "k", "value": "v" }),
            ),
            missing.clone(),
        ),
        (
            op(U2, "remove_fact", json!({ "id": P1, "key": "city" })),
            missing.clone(),
        ),
        (
            op(U2, "delete_profile", json!({ "id": P2 })),
            missing.clone(),
        ),
        (
            op(U1, "get_profile", json!({ "id": "e975a9be" })),
            missing.clone(),
        ),
        (
            op(U1, "delete_profile", json!({ "id": "e975a9be" })),
            missing,
        ),
    ]
}

/// Fresh times and `learnedAt` stamps masked, seeded (2020) kept. Each new id
/// becomes `<new N>`, N counting distinct ids in order of first appearance
/// within `v`, so identity survives: mask answers and rows as ONE document.
fn mask(v: &Value) -> Value {
    let time = fancy_regex::Regex::new(r"20(?!20-)\d\d-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z").unwrap();
    let id = fancy_regex::Regex::new(
        r"(?!(?:11111111|22222222|33333333|aaaaaaaa|bbbbbbbb|cccccccc)-)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
    )
    .unwrap();
    let text = v.to_string();
    let text = time.replace_all(&text, "<time>");
    let mut seen: Vec<String> = Vec::new();
    let text = id.replace_all(&text, |c: &fancy_regex::Captures<str>| {
        let id = &c[0];
        let n = seen.iter().position(|s| s == id).unwrap_or_else(|| {
            seen.push(id.to_owned());
            seen.len() - 1
        });
        format!("<new {}>", n + 1)
    });
    serde_json::from_str(&text).unwrap()
}

/// Answers and rows masked together (see [`mask`]).
fn snapshot(answers: Vec<Value>, rows: Value) -> Value {
    mask(&json!({ "answers": answers, "rows": rows }))
}

/// The backfilled `grace-hopper` links of U1 point at the profile op 10
/// created, not merely at some new id.
fn assert_backfill_targets_created_profile(doc: &Value) {
    let created = doc["answers"][10]["result"]["profile"]["id"]
        .as_str()
        .unwrap();
    assert!(created.starts_with("<new "), "{created}");
    let targets: Vec<&str> = doc["rows"]["links"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| {
            let cols: Vec<&str> = row.as_str().unwrap().split(" | ").collect();
            (cols[3] == "profile").then_some(cols[4])
        })
        .collect();
    assert_eq!(targets, [created, created], "backfill targets: {doc}");
}

fn node(url: &str, ops: &[Value]) -> Vec<Value> {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/profiles-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("TZ", "UTC")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "profiles peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust(db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let group: Arc<dyn ToolGroup> = Arc::new(Profiles::new(db.clone()));
    let mut answers = Vec::new();
    for op in ops {
        let ctx = ToolContext {
            agent_id: "agent-1".into(),
            user_id: op["ctx"]["userId"].as_str().unwrap().into(),
            role: "general".into(),
            ..ToolContext::default()
        };
        let (g, name, args) = (
            Arc::clone(&group),
            op["tool"].as_str().unwrap().to_owned(),
            op["args"].as_object().cloned().unwrap(),
        );
        let answer = tokio::task::spawn_blocking(move || call(g.as_ref(), &name, &args, &ctx))
            .await
            .unwrap();
        answers.push(match answer {
            Ok(result) => json!({ "result": result }),
            Err(e) => json!({ "error": e.message() }),
        });
    }
    answers
}

async fn rows(db: &PgPool) -> Value {
    let q = |sql: &'static str| async move {
        sqlx::query_scalar::<_, String>(sql)
            .fetch_all(db)
            .await
            .unwrap()
    };
    json!({
        "profiles": q(r#"SELECT concat_ws(' | ', id::text, user_id::text, name, coalesce(relationship, '-'), category,
                coalesce(facts::text, 'null'), coalesce(is_user_profile::text, 'null'),
                to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), updated_at = created_at)
            FROM profiles ORDER BY name, user_id"#).await,
        "links": q(r"SELECT concat_ws(' | ', id::text, user_id::text, to_ref, coalesce(to_type, '-'), coalesce(to_id::text, '-'),
                coalesce(confidence::text, '-'), origin, link_type, updated_at > '2020-12-31')
            FROM knowledge_links ORDER BY id").await,
    })
}

/// One seeded database per side, copied from the migrated one.
async fn databases(url: &str, pool: PgPool) -> (String, String) {
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    for name in ["node_side", "rust_side"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE octipus"
        )))
        .execute(&admin)
        .await
        .unwrap();
        let db = PgPool::connect(&url.replace("/octipus", &format!("/{name}")))
            .await
            .unwrap();
        sqlx::raw_sql(SEED).execute(&db).await.unwrap();
        db.close().await;
    }
    admin.close().await;
    (
        url.replace("/octipus", "/node_side"),
        url.replace("/octipus", "/rust_side"),
    )
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/profiles.json (record with RECORD_PROFILES_FIXTURE=1)"),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ops();

    let node_answers = node(&node_url, &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(node_answers, rows(&node_db).await);

    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let rust_answers = rust(&rust_db, &ops).await;
    let rust_got = snapshot(rust_answers, rows(&rust_db).await);

    assert_eq!(got["answers"].as_array().unwrap().len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["answers"][i], got["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_eq!(rust_got["rows"], got["rows"], "the rows differ");
    assert_backfill_targets_created_profile(&got);
    assert_backfill_targets_created_profile(&rust_got);

    // #23 is fixed in Node too (upstream #602): another user's profile by id
    // answers "Profile not found." on both backends and nothing is written.
    // Node still has #10 (a malformed id leaks the query).
    let (defects, expected): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    let before = rows(&node_db).await;
    let node_defects = node(&node_url, &defects);
    assert_eq!(node_defects[..5], expected[..5], "Node owner scoping");
    assert_eq!(rows(&node_db).await, before, "Node wrote on a refused call");
    assert!(
        node_defects[5]["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("Failed query")),
        "{}",
        node_defects[5]
    );

    if std::env::var_os("RECORD_PROFILES_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&got).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_eq!(recorded(), got, "Node no longer gives the recorded answers");
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let got = snapshot(rust(&db, &ops()).await, rows(&db).await);
    assert_backfill_targets_created_profile(&got);
    assert_eq!(got, recorded());
}

/// Known issues #23 and #10: no access to another user's profile by id,
/// no SQL in an answer, and the other user's rows untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_fixes_node_defects() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let before = rows(&db).await;
    let (ops, expected): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    assert_eq!(rust(&db, &ops).await, expected);
    assert_eq!(rows(&db).await, before, "a refused call wrote");
}

/// The fixture exercises every outcome the test claims to cover.
#[test]
fn fixture_is_not_degenerate() {
    let text = recorded().to_string();
    for needle in [
        "linkedMeetings",
        "already exists",
        "Missing required parameter",
        "No fields to update",
        "cryptanalyst",
        "Profile deleted.",
        "Profile not found.",
        "Found 2 profiles",
        "Expected a user id (uuid), got \\\"system\\\"",
        "No profiles found matching the query.",
        "2020-01-01T10:00:00.123Z",
        "<time>",
        "<new 1>",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
    assert_backfill_targets_created_profile(&recorded());
}

/// Regression for the review of aa83b819: a link aimed at a different new id
/// (here another created profile) must not pass as equal, and must fail the
/// backfill check, although both ids are "new".
#[test]
fn mismatched_backfill_targets_are_rejected() {
    let (grace, other) = (
        "e975a9be-0000-4000-8000-000000000001",
        "e975a9be-0000-4000-8000-000000000002",
    );
    let doc = |target: &str| {
        let mut answers = vec![json!(null); 12];
        answers[10] = json!({ "result": { "profile": { "id": grace } } });
        answers[11] = json!({ "result": { "profile": { "id": other } } });
        let link = |n: u8| {
            format!(
                "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb{n} | {U1} | grace-hopper | profile | {target} | - | wikilink | mentions | t"
            )
        };
        snapshot(
            answers,
            json!({ "profiles": [], "links": [link(1), link(4)] }),
        )
    };
    let (good, bad) = (doc(grace), doc(other));
    assert_backfill_targets_created_profile(&good);
    assert_ne!(good["rows"], bad["rows"], "a wrong target masked as equal");
    let caught = std::panic::catch_unwind(|| assert_backfill_targets_created_profile(&bad));
    assert!(caught.is_err(), "a wrong backfill target passed");
}

/// A closed pool deterministically exercises real query failures without
/// shutting down a server or depending on network timing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_failures_never_expose_queries_or_parameters() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    let calls = vec![
        op(U1, "list_profiles", json!({})),
        op(U1, "get_profile", json!({ "id": P1 })),
        op(U1, "get_profile", json!({ "name": "private-name" })),
        op(U1, "create_profile", json!({ "name": "private-name" })),
        op(
            U1,
            "update_profile",
            json!({ "id": P1, "name": "private-name" }),
        ),
        op(
            U1,
            "add_fact",
            json!({ "id": P1, "key": "private-key", "value": "private-value" }),
        ),
        op(U1, "remove_fact", json!({ "id": P1, "key": "private-key" })),
        op(U1, "delete_profile", json!({ "id": P1 })),
        op(U1, "search_profiles", json!({ "query": "private-name" })),
    ];
    let answers = rust(&db, &calls).await;
    assert_eq!(
        answers,
        vec![json!({ "error": "Profile query failed." }); calls.len()]
    );
}

/// Invalid identifiers must short circuit before SQL, including writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_ids_are_not_found_without_database_access() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    let mut calls = Vec::new();
    for id in [
        "bad-id",
        "' OR true --",
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa",
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaZ",
    ] {
        for (tool, args) in [
            ("get_profile", json!({ "id": id })),
            ("update_profile", json!({ "id": id, "name": "x" })),
            ("add_fact", json!({ "id": id, "key": "k", "value": "v" })),
            ("remove_fact", json!({ "id": id, "key": "k" })),
            ("delete_profile", json!({ "id": id })),
        ] {
            calls.push(op(U1, tool, args));
        }
    }
    assert_eq!(
        rust(&db, &calls).await,
        vec![json!({ "result": { "error": "Profile not found." } }); calls.len()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_handler_rejects_invalid_callers_before_database_access() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    for user in [
        "",
        "system",
        "not-a-uuid",
        "11111111-1111-4111-8111-11111111111Z",
    ] {
        let calls = vec![
            op(user, "list_profiles", json!({})),
            op(user, "get_profile", json!({ "id": P1 })),
            op(user, "create_profile", json!({ "name": "x" })),
            op(user, "update_profile", json!({ "id": P1, "name": "x" })),
            op(
                user,
                "add_fact",
                json!({ "id": P1, "key": "k", "value": "v" }),
            ),
            op(user, "remove_fact", json!({ "id": P1, "key": "k" })),
            op(user, "delete_profile", json!({ "id": P1 })),
            op(user, "search_profiles", json!({ "query": "x" })),
        ];
        let expected =
            json!({ "error": format!("Expected a user id (uuid), got {}", json!(user)) });
        assert_eq!(rust(&db, &calls).await, vec![expected; calls.len()]);
    }
}

/// Extend live parity without replacing the original 36-call recording.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unicode_quotes_and_id_precedence_match_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let calls = vec![
        op(
            U3,
            "create_profile",
            json!({ "name": "O'Connor 日本語", "category": "organization", "relationship": "collaborator" }),
        ),
        op(U1, "search_profiles", json!({ "query": "O'Connor" })),
        op(U3, "search_profiles", json!({ "query": "O'Connor 日本語" })),
        op(U1, "get_profile", json!({ "id": P2, "name": "Patrice" })),
        op(
            U1,
            "add_fact",
            json!({ "id": P2, "key": "quote", "value": "O'Connor 日本語", "source": null }),
        ),
        op(U1, "search_profiles", json!({ "query": "O'Connor" })),
        op(U1, "remove_fact", json!({ "id": P2, "key": "quote" })),
        op(
            U1,
            "update_profile",
            json!({ "id": P2, "name": "", "relationship": "" }),
        ),
        op(U1, "search_profiles", json!({ "query": "' OR true --" })),
    ];
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let want = snapshot(node(&node_url, &calls), rows(&node_db).await);
    let db = PgPool::connect(&rust_url).await.unwrap();
    let got = snapshot(rust(&db, &calls).await, rows(&db).await);
    assert_eq!(got, want);
    let answers = &got["answers"];
    assert_eq!(answers[1]["result"]["profiles"], json!([]));
    assert_eq!(answers[3]["result"]["id"], P2);
    assert_eq!(answers[8]["result"]["profiles"], json!([]));
}

/// Null facts are legal Node-era data: adding then removing a fact must
/// work, retain ownership, and leave unrelated profiles unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn null_facts_support_owned_round_trip_and_reject_foreign_name_search() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let before = rows(&db).await;
    let answers = rust(
        &db,
        &[
            op(U1, "get_profile", json!({ "name": "Alan Kay" })),
            op(U1, "search_profiles", json!({ "query": "Alan Kay" })),
            op(
                U2,
                "add_fact",
                json!({ "id": P3, "key": "city", "value": "Paris" }),
            ),
            op(U2, "remove_fact", json!({ "id": P3, "key": "city" })),
            op(U2, "get_profile", json!({ "id": P3 })),
        ],
    )
    .await;
    assert_eq!(
        answers[0]["result"]["error"],
        "No profile found matching \"Alan Kay\"."
    );
    assert_eq!(answers[1]["result"]["profiles"], json!([]));
    assert_eq!(
        answers[2]["result"]["profile"]["facts"][0]["value"],
        "Paris"
    );
    assert_eq!(answers[3]["result"]["profile"]["facts"], json!([]));
    assert_eq!(answers[4]["result"]["facts"], json!([]));
    assert_eq!(answers[4]["result"]["name"], "Alan Kay");
    let after = rows(&db).await;
    assert_eq!(before["links"], after["links"]);
    let unrelated = |snapshot: &Value| {
        snapshot["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| !row.as_str().unwrap().starts_with(P3))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(unrelated(&before), unrelated(&after));
}

/// A foreign id must behave exactly like an absent id, even when the caller
/// supplies an owned name as a fallback. Repeated denials must preserve every
/// column, including timestamps, facts and knowledge-link targets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_and_absent_ids_deny_name_fallback_without_any_writes() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let exact_rows = |db: PgPool| async move {
        sqlx::query_scalar::<_, String>(
            r"SELECT jsonb_build_object(
                'profiles', (SELECT jsonb_agg(p ORDER BY p.id) FROM profiles p),
                'links', (SELECT jsonb_agg(k ORDER BY k.id) FROM knowledge_links k))::text",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let node_before = exact_rows(node_db.clone()).await;
    let rust_before = exact_rows(rust_db.clone()).await;
    assert_eq!(node_before, rust_before);

    let mut calls = Vec::new();
    for (user, foreign, owned_name) in [
        (U1, P3, "Patrice"),
        (U2, P1, "Alan Kay"),
        (U3, P1, "Patrice"),
    ] {
        for id in [foreign, ABSENT] {
            for (tool, args) in [
                ("get_profile", json!({ "id": id, "name": owned_name })),
                ("update_profile", json!({ "id": id, "name": owned_name })),
                (
                    "add_fact",
                    json!({ "id": id, "key": "city", "value": "changed" }),
                ),
                ("remove_fact", json!({ "id": id, "key": "city" })),
                ("delete_profile", json!({ "id": id })),
            ] {
                calls.push(op(user, tool, args));
            }
        }
    }
    // Retry the same rejected writes to catch delayed or partial mutation.
    calls.extend(calls.clone());
    let expected = vec![json!({ "result": { "error": "Profile not found." } }); calls.len()];
    assert_eq!(node(&node_url, &calls), expected, "Node denial contract");
    assert_eq!(
        rust(&rust_db, &calls).await,
        expected,
        "Rust denial contract"
    );
    assert_eq!(exact_rows(node_db.clone()).await, node_before);
    assert_eq!(exact_rows(rust_db.clone()).await, rust_before);

    // Ownership still permits reads after the denied operations, including a
    // Node-era profile whose facts column is SQL NULL.
    let owned = [
        op(U1, "get_profile", json!({ "id": P1 })),
        op(U2, "get_profile", json!({ "id": P3 })),
    ];
    let node_owned = node(&node_url, &owned);
    let rust_owned = rust(&rust_db, &owned).await;
    assert_eq!(rust_owned, node_owned);
    assert_eq!(rust_owned[0]["result"]["id"], P1);
    assert_eq!(rust_owned[1]["result"]["id"], P3);
}

/// Opt-in timing with correctness assertions, isolated data and no flaky
/// machine-dependent latency threshold. Includes blocking-pool dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "opt-in profile lookup timing; no machine-dependent pass threshold"]
async fn benchmark_owned_profile_lookup() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let calls = [op(U1, "get_profile", json!({ "id": P1 }))];
    for _ in 0..10 {
        assert_eq!(rust(&db, &calls).await[0]["result"]["id"], P1);
    }
    let mut times = Vec::new();
    for _ in 0..100 {
        let start = std::time::Instant::now();
        let answers = rust(&db, &calls).await;
        times.push(start.elapsed());
        assert_eq!(answers[0]["result"]["id"], P1);
        assert_eq!(answers[0]["result"]["facts"].as_array().unwrap().len(), 2);
    }
    times.sort_unstable();
    eprintln!(
        "profile get: 100 samples, p50={:?}, p95={:?}",
        times[49], times[94]
    );
}
