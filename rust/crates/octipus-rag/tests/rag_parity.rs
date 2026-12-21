//! RAG ranking parity: a fixed corpus with fake (hand-written) embeddings,
//! searched by Node's `EmbeddingService` (tests/rag-peer.ts) and by this
//! crate, must give the same rows in the same order with the same scores.
//! `fixtures/rag-ranking.json` is Node's answer, recorded with
//! `RECORD_RAG_FIXTURE=1`; it keeps the check alive once src/ is gone.
//! Needs Docker and, for the live comparison, the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;

use common::{Pg, node_command, repo_root};
use octipus_rag::{
    AnyTermOptions, GuestKnowledge, KnowledgeScope, SearchScope, fts_search, hybrid_search,
    hybrid_search_any_term, vector_search,
};
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W_PERSONAL: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const W_SPACE: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const NOTE_ARCHIVED: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const NOTE_SPACE: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const FILES_ROOT: &str = "/srv/octipus/spaces/bbbbbbbb/files";

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rag-ranking.json")
}

/// (n, user, workspace, purpose, source, content, vector, age days, verified days ago, metadata, section path)
type CorpusRow = (
    u8,
    Option<&'static str>,
    Option<&'static str>,
    &'static str,
    String,
    &'static str,
    &'static str,
    i32,
    Option<i32>,
    &'static str,
    Option<&'static str>,
);

#[rustfmt::skip]
fn corpus() -> Vec<CorpusRow> {
    vec![
        (1, Some(U1), None, "note", "note:n1".into(), "Invoice payment terms are thirty days net for every customer invoice.", "[0.9,0.1,0,0]", 10, None, "{}", None),
        (2, Some(U1), None, "note", "note:n2".into(), "Payment reminders go out after the invoice is overdue.", "[0.7,0.3,0.1,0]", 400, None, "{}", None),
        (3, Some(U1), Some(W_PERSONAL), "document", "/docs/contract.pdf".into(), "The contract defines payment milestones and penalties.", "[0.5,0.5,0.5,0]", 30, Some(1), r#"{"title":"Contract"}"#, None),
        (4, Some(U1), None, "lesson", "note:n4".into(), "Lesson: always attach the invoice number INV2024 to payment reminders.", "[0.2,0.9,0,0.1]", 5, None, "{}", None),
        (5, Some(U1), None, "message", "chat:1".into(), "We talked about holiday plans and the weather.", "[0,0,1,0]", 2, None, "{}", None),
        (6, Some(U1), None, "note", format!("note:{NOTE_ARCHIVED}"), "Archived invoice payment note must never appear.", "[1,0,0,0.01]", 1, None, "{}", None),
        (7, Some(U2), None, "note", "note:u2".into(), "Another user's invoice payment secret.", "[1,0.01,0,0]", 1, None, "{}", None),
        (8, None, None, "document", "docs/billing.md".into(), "Octipus billing docs: invoice export and payment settings.", "[0.8,0.2,0,0]", 50, None, r#"{"source":"octipus-docs"}"#, None),
        (9, Some(U1), Some(W_SPACE), "note", format!("note:{NOTE_SPACE}"), "Space alpha invoice checklist for the team.", "[0.85,0,0.15,0]", 20, None, "{}", None),
        (10, Some(U1), Some(W_SPACE), "document", format!("{FILES_ROOT}/alpha/plan.md"), "Team alpha payment plan document for the invoice run.", "[0.6,0.4,0,0]", 15, None, "{}", None),
        (11, Some(U1), Some(W_SPACE), "document", format!("{FILES_ROOT}/beta/x.md"), "Beta invoice draft.", "[0.9,0,0,0.1]", 8, None, "{}", None),
        (12, Some(U1), None, "note", "note:n1".into(), "Net thirty days invoice payment applies to wholesale accounts too.", "[0.88,0.12,0,0]", 12, None, "{}", Some("{Billing,Terms}")),
        (13, Some(U1), None, "document", "doc:big".into(), "Invoice invoice invoice payment payment.", "[0.1,0.1,0.1,0.9]", 3, None, "{}", None),
        (14, Some(U1), Some(W_PERSONAL), "note", "note:n14".into(), "Unrelated gardening tips about tomatoes.", "[0.95,0.05,0,0]", 100, None, "{}", None),
    ]
}

/// The corpus: personal, other-user, product-docs, space and archived-note
/// rows; distinct vectors and ages so no two candidates tie.
async fn seeded() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    for sql in [
        format!(
            "INSERT INTO users (id, username, email) VALUES ('{U1}', 'u1', 'u1@example.test'), ('{U2}', 'u2', 'u2@example.test')"
        ),
        format!(
            "INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W_PERSONAL}', '{U1}', 'personal', 'P', 'p', '/w/p'), ('{W_SPACE}', NULL, 'shared', 'S', 's', '/w/s')"
        ),
        format!(
            "INSERT INTO notes (id, user_id, workspace_id, slug, title, body_sha256, archived_at) VALUES
             ('{NOTE_ARCHIVED}', '{U1}', NULL, 'old/archived', 'Old', 'x', now()),
             ('{NOTE_SPACE}', '{U1}', '{W_SPACE}', 'alpha/checklist', 'Checklist', 'y', NULL)"
        ),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&pool).await.unwrap();
    }
    // (n, user, workspace, purpose, source, content, vector, age days, verified days ago, metadata, section path)
    let rows = corpus();
    for (n, user, ws, purpose, source, content, vector, age, verified, metadata, section) in rows {
        sqlx::query(
            "INSERT INTO embeddings (id, user_id, workspace_id, purpose, source_id, content, embedding, model,
                 content_sha256, embedding_version, metadata, section_path, heading_level, created_at, last_verified_at)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7::vector, 'fake', md5($6), 'fake/4', $8::jsonb,
                 $9::text[], CASE WHEN $9::text IS NULL THEN NULL ELSE 2 END,
                 now() - make_interval(days => $10), now() - make_interval(days => $11))",
        )
        .bind(format!("00000000-0000-4000-8000-0000000000{n:02}"))
        .bind(user)
        .bind(ws)
        .bind(purpose)
        .bind(source)
        .bind(content)
        .bind(vector)
        .bind(metadata)
        .bind(section)
        .bind(age)
        .bind(verified)
        .execute(&pool)
        .await
        .unwrap();
    }
    (pg, pool)
}

fn personal(ws: Option<&str>) -> Value {
    json!({ "kind": "personal", "userId": U1, "workspaceId": ws })
}

/// The searches, in the peer's op format.
fn ops() -> Vec<Value> {
    let q = "invoice payment";
    let recall = "Please check invoice INV2024 payment reminders for wholesale accounts";
    vec![
        json!({ "fn": "hybrid", "knowledge": personal(None), "query": q, "vector": [1, 0, 0, 0], "limit": 10 }),
        json!({ "fn": "hybrid", "knowledge": personal(Some(W_PERSONAL)), "query": q, "vector": [0.6, 0.8, 0, 0], "limit": 5,
                "purposes": ["note", "lesson"], "alpha": 0.4, "minSimilarity": 0.8 }),
        json!({ "fn": "hybrid", "knowledge": { "kind": "install" }, "query": q, "vector": [1, 0, 0, 0], "limit": 8,
                "purposes": ["document"], "globalDocsOnly": true }),
        json!({ "fn": "hybrid", "knowledge": personal(None), "query": q, "vector": null, "error": "provider down", "limit": 5 }),
        json!({ "fn": "fts", "knowledge": personal(None), "query": "payment", "vector": null, "limit": 5 }),
        json!({ "fn": "vector", "knowledge": personal(None), "query": q, "vector": [1, 0, 0, 0], "limit": 10, "minSimilarity": 0.3 }),
        json!({ "fn": "vector", "knowledge": personal(Some(W_PERSONAL)), "query": q, "vector": [0.3, 0.3, 0.3, 0.3], "limit": 4,
                "purposes": ["document"] }),
        json!({ "fn": "hybrid", "knowledge": { "kind": "space", "workspaceId": W_SPACE }, "query": "invoice", "vector": [1, 0, 0, 0],
                "limit": 10, "alpha": 0.7 }),
        json!({ "fn": "hybrid", "knowledge": { "kind": "space", "workspaceId": W_SPACE,
                "guest": { "folders": ["Alpha", "alpha"], "filesRoot": FILES_ROOT } }, "query": q, "vector": [0.7, 0.3, 0, 0], "limit": 10 }),
        json!({ "fn": "anyTerm", "knowledge": personal(None), "query": recall, "vector": [0.9, 0.1, 0, 0], "limit": 10,
                "perSource": 1, "excludeProductDocs": true }),
        json!({ "fn": "anyTerm", "knowledge": personal(None), "query": recall, "vector": null, "error": "provider down", "limit": 10 }),
        json!({ "fn": "anyTerm", "knowledge": { "kind": "install" }, "query": recall, "vector": [0.5, 0.5, 0, 0], "limit": 6,
                "purposes": ["note", "document"], "alpha": 0.5, "perSource": 2 }),
        json!({ "fn": "anyTerm", "knowledge": personal(None), "query": "the and of", "vector": [1, 0, 0, 0], "limit": 3 }),
    ]
}

fn knowledge(v: &Value) -> KnowledgeScope {
    let s = |k: &str| v[k].as_str().map(str::to_owned);
    match v["kind"].as_str().unwrap() {
        "install" => KnowledgeScope::Install,
        "personal" => KnowledgeScope::Personal {
            user_id: s("userId").unwrap(),
            workspace_id: s("workspaceId"),
        },
        _ => KnowledgeScope::Space {
            workspace_id: s("workspaceId").unwrap(),
            guest: v.get("guest").map(|g| GuestKnowledge {
                folders: g["folders"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|f| f.as_str().unwrap().to_owned())
                    .collect(),
                files_root: g["filesRoot"].as_str().unwrap().to_owned(),
            }),
        },
    }
}

/// Run `op` through this crate, serialised like the peer's output.
async fn rust(db: &PgPool, op: &Value) -> Value {
    let k = knowledge(&op["knowledge"]);
    let query = op["query"].as_str().unwrap();
    let vector: Option<Vec<f64>> = op["vector"]
        .as_array()
        .map(|a| a.iter().map(|x| x.as_f64().unwrap()).collect());
    let limit = op["limit"].as_i64().unwrap();
    let purposes: Vec<String> = op["purposes"]
        .as_array()
        .map(|a| a.iter().map(|p| p.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default();
    let alpha = op["alpha"].as_f64().unwrap_or(0.6);
    let min = op["minSimilarity"].as_f64().unwrap_or(0.0);
    let scope = SearchScope {
        global_docs_only: op["globalDocsOnly"].as_bool().unwrap_or(false),
        skip_access: true,
        ..SearchScope::default()
    };
    let out = match op["fn"].as_str().unwrap() {
        "hybrid" => serde_json::to_value(
            hybrid_search(
                db,
                &k,
                query,
                vector.as_deref(),
                limit,
                &purposes,
                alpha,
                min,
                &scope,
            )
            .await
            .unwrap(),
        ),
        "fts" => serde_json::to_value(
            fts_search(db, &k, query, limit, &purposes, &scope)
                .await
                .unwrap(),
        ),
        "vector" => serde_json::to_value(
            vector_search(
                db,
                &k,
                vector.as_deref().unwrap(),
                limit,
                &purposes,
                min,
                &scope,
            )
            .await
            .unwrap(),
        ),
        _ => {
            let options = AnyTermOptions {
                purposes,
                exclude_product_docs: op["excludeProductDocs"].as_bool().unwrap_or(false),
                per_source: op["perSource"].as_f64(),
                alpha,
                scope,
                timeout: None,
            };
            let embedding = vector
                .as_deref()
                .ok_or_else(|| op["error"].as_str().unwrap().to_owned());
            serde_json::to_value(
                hybrid_search_any_term(db, &k, query, embedding, limit, &options)
                    .await
                    .unwrap(),
            )
        }
    };
    out.unwrap()
}

fn node(pg: &Pg, ops: &[Value]) -> Vec<Value> {
    let out = node_command(
        &pg.url,
        &repo_root().join("rust/crates/octipus-rag/tests/rag-peer.ts"),
    )
    .arg(Value::Array(ops.to_vec()).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "rag peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

/// Numbers compare as f64 (JavaScript prints `0`, serde `0.0`).
/// `matchedLexemes` comes from a set operation (no order promised): sorted.
/// With `mask_times`, absolute verification times become `"<set>"`, so the
/// recorded fixture does not depend on the day it was recorded.
fn normalise(v: &mut Value, mask_times: bool) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(|x| normalise(x, mask_times)),
        Value::Object(o) => {
            if let Some(Value::Array(m)) = o.get_mut("matchedLexemes") {
                m.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
            if mask_times
                && let Some(t) = o.get_mut("lastVerifiedAt")
                && !t.is_null()
            {
                *t = json!("<set>");
            }
            o.values_mut().for_each(|x| normalise(x, mask_times));
        }
        // ponytail: 6 decimals, because pgvector's float32 maths differs in
        // the 7th between CPUs (CI runner vs the recording machine).
        Value::Number(n) => {
            let x = (n.as_f64().unwrap() * 1e6).round() / 1e6;
            *n = serde_json::Number::from_f64(x).unwrap();
        }
        _ => {}
    }
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/rag-ranking.json (record with RECORD_RAG_FIXTURE=1)");
    let mut v: Vec<Value> = serde_json::from_str(&text).unwrap();
    for x in &mut v {
        normalise(x, true);
    }
    v
}

/// Node and Rust on the same database: equal, scores included; and Node's
/// answer is still the recorded fixture.
#[tokio::test]
async fn rust_ranks_like_node() {
    let (pg, db) = seeded().await;
    let ops = ops();
    let mut from_node = Value::Array(node(&pg, &ops));
    normalise(&mut from_node, false);
    for (i, op) in ops.iter().enumerate() {
        let mut got = rust(&db, op).await;
        normalise(&mut got, false);
        assert_eq!(got, from_node[i], "op {i} differs from Node: {op}");
    }
    normalise(&mut from_node, true);
    if std::env::var_os("RECORD_RAG_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        Value::Array(recorded()),
        "Node's ranking moved away from the recorded fixture"
    );
}

/// Rust alone against the recorded Node answer (survives the removal of src/).
#[tokio::test]
async fn rust_ranks_like_the_recorded_fixture() {
    let (_pg, db) = seeded().await;
    let want = recorded();
    let ops = ops();
    assert_eq!(
        want.len(),
        ops.len(),
        "fixture and ops out of step; re-record"
    );
    for (i, op) in ops.iter().enumerate() {
        let mut got = rust(&db, op).await;
        normalise(&mut got, true);
        assert_eq!(
            got, want[i],
            "op {i} differs from the recorded Node ranking: {op}"
        );
    }
}

/// The corpus exercises what the parity claims: every leg, the scope
/// boundaries, the per-source cap and the fallback (guards the fixture
/// against degenerating into empty answers).
#[test]
fn fixture_is_not_degenerate() {
    let want = recorded();
    let ids = |v: &Value| -> Vec<String> {
        let list = v.get("candidates").unwrap_or(v);
        list.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap()[34..].to_owned())
            .collect()
    };
    let all: Vec<String> = want.iter().flat_map(ids).collect();
    // The archived note (06) never surfaces; the other user's row (07) only
    // in the install scope (op 11).
    assert!(!all.iter().any(|i| i == "06"), "{all:?}");
    let others: Vec<String> = want
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 11)
        .flat_map(|(_, v)| ids(v))
        .collect();
    assert!(!others.iter().any(|i| i == "07"), "{others:?}");
    assert!(ids(&want[11]).contains(&"07".to_owned()));
    // The personal hybrid search reaches beyond the keyword leg (14 is vector-only).
    assert!(ids(&want[0]).contains(&"14".to_owned()));
    // Global docs: only the product docs row.
    assert_eq!(ids(&want[2]), ["08"]);
    // The guest sees the alpha folder's note and file, not beta.
    let guest = ids(&want[8]);
    assert!(
        guest.contains(&"09".into())
            && guest.contains(&"10".into())
            && !guest.contains(&"11".into()),
        "{guest:?}"
    );
    // The embedding failure is reported and the keyword leg still answers.
    assert_eq!(want[10]["embeddingError"], "provider down");
    assert!(!ids(&want[10]).is_empty());
    // Per-source cap 1: note:n1 (01, 12) appears once.
    let capped = ids(&want[9]);
    assert_eq!(
        capped.iter().filter(|i| *i == "01" || *i == "12").count(),
        1,
        "{capped:?}"
    );
}

/// Exercise boundary inputs against the real Node implementation without
/// changing the accepted ranking fixture. Each test owns its database.
#[tokio::test]
async fn boundary_searches_match_node() {
    let (pg, db) = seeded().await;
    let mut cases = Vec::new();
    for function in ["vector", "fts", "hybrid", "anyTerm"] {
        cases.push(json!({"fn": function, "knowledge": personal(None),
            "query": "invoice payment", "vector": [1, 0, 0, 0], "limit": 0}));
        cases.push(json!({"fn": function, "knowledge": personal(None),
            "query": "invoice payment", "vector": [1, 0, 0, 0], "limit": 10,
            "purposes": ["unknown-purpose"]}));
    }
    for query in ["", "!!!", "nonexistentlexeme"] {
        cases.push(json!({"fn": "hybrid", "knowledge": personal(None),
            "query": query, "vector": null, "error": "offline", "limit": 10}));
    }
    cases.push(json!({"fn": "vector", "knowledge": personal(None),
        "query": "invoice", "vector": [1, 0, 0, 0], "limit": 10,
        "minSimilarity": 1.01}));
    cases.push(json!({"fn": "hybrid", "knowledge": {"kind": "space",
        "workspaceId": W_SPACE, "guest": {"folders": [], "filesRoot": FILES_ROOT}},
        "query": "invoice payment", "vector": [1, 0, 0, 0], "limit": 10}));
    for cap in [0.0, 1.9] {
        cases.push(json!({"fn": "anyTerm", "knowledge": personal(None),
            "query": "invoice payment", "vector": [1, 0, 0, 0], "limit": 10,
            "perSource": cap}));
    }
    let mut expected = Value::Array(node(&pg, &cases));
    normalise(&mut expected, false);
    for (i, op) in cases.iter().enumerate() {
        let mut got = rust(&db, op).await;
        normalise(&mut got, false);
        assert_eq!(got, expected[i], "boundary case {i}: {op}");
        let rows = got.get("candidates").unwrap_or(&got).as_array().unwrap();
        match i {
            0..=11 => assert!(rows.is_empty(), "boundary case {i} must be empty"),
            12 => {
                // No guest folders grants no private rows, but global docs remain readable.
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["sourceId"], "docs/billing.md");
            }
            _ => {
                let sources: Vec<_> = rows.iter().map(|r| r["sourceId"].clone()).collect();
                assert!(!sources.is_empty());
                for source in &sources {
                    assert_eq!(sources.iter().filter(|s| *s == source).count(), 1);
                }
            }
        }
    }
}

#[tokio::test]
async fn invalid_vectors_fail_without_poisoning_the_connection() {
    let (_pg, db) = seeded().await;
    let scope = SearchScope {
        skip_access: true,
        ..SearchScope::default()
    };
    for vector in [
        vec![],
        vec![f64::NAN],
        vec![f64::INFINITY],
        vec![f64::NEG_INFINITY],
    ] {
        let result =
            vector_search(&db, &KnowledgeScope::Install, &vector, 5, &[], 0.0, &scope).await;
        assert!(
            matches!(result, Err(octipus_rag::Error::InvalidVector(_))),
            "{result:?}"
        );
    }
    // Finite vectors with the wrong dimension are rejected by pgvector.
    let result = vector_search(
        &db,
        &KnowledgeScope::Install,
        &[1.0, 0.0],
        5,
        &[],
        0.0,
        &scope,
    )
    .await;
    assert!(
        matches!(result, Err(octipus_rag::Error::Db(_))),
        "{result:?}"
    );
    let rows = vector_search(
        &db,
        &KnowledgeScope::Install,
        &[1.0, 0.0, 0.0, 0.0],
        1,
        &[],
        0.0,
        &scope,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
}

#[test]
fn keyword_budget_deduplicates_before_truncation_and_uses_unicode_numbers() {
    use octipus_rag::{MAX_KEYWORD_LEXEMES, keyword_leg_lexemes};
    let mut words = vec!["duplicate".to_owned(); 30];
    words.extend((0..20).map(|i| format!("id{i:02}")));
    let expected: Vec<_> = (0..MAX_KEYWORD_LEXEMES)
        .map(|i| format!("id{i:02}"))
        .collect();
    assert_eq!(keyword_leg_lexemes(&words), expected);
    assert!(keyword_leg_lexemes(&[]).is_empty());
    assert_eq!(
        keyword_leg_lexemes(&["lengthy".into(), "x²".into(), "x٣".into()]),
        ["x²", "x٣", "lengthy"]
    );
}

/// Guest folders are matched against note slugs in `slugify` form, so a
/// slug that differs from Node's grants a different note set. Every
/// JavaScript whitespace char, U+0085 (Rust whitespace, not JavaScript's)
/// and Unicode case mappings go through Node's `guestNoteFolders`; then a
/// guest of folder `a<NEL>b` must see note `ab`, never note `a-b`.
#[tokio::test]
async fn guest_folder_slugs_match_node() {
    const NOTE_AB: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    const NOTE_A_B: &str = "ffffffff-ffff-4fff-8fff-ffffffffffff";
    let (pg, db) = seeded().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO notes (id, user_id, workspace_id, slug, title, body_sha256) VALUES
         ('{NOTE_AB}', '{U1}', '{W_SPACE}', 'ab', 'AB', 'ab'),
         ('{NOTE_A_B}', '{U1}', '{W_SPACE}', 'a-b', 'A-B', 'a-b');
         INSERT INTO embeddings (id, user_id, workspace_id, purpose, source_id, content, embedding, model,
             content_sha256, embedding_version, metadata)
         VALUES ('00000000-0000-4000-8000-000000000098', '{U1}', '{W_SPACE}', 'note', 'note:{NOTE_AB}',
                 'Guest ab invoice.', '[1,0,0,0]', 'fake', md5('ab'), 'fake/4', '{{}}'),
                ('00000000-0000-4000-8000-000000000099', '{U1}', '{W_SPACE}', 'note', 'note:{NOTE_A_B}',
                 'Guest a-b invoice.', '[1,0,0,0]', 'fake', md5('a-b'), 'fake/4', '{{}}')"
    )))
    .execute(&db)
    .await
    .unwrap();

    let mut inputs: Vec<String> = [
        '\t', '\n', '\u{b}', '\u{c}', '\r', ' ', '\u{85}', '\u{a0}', '\u{1680}', '\u{180e}',
        '\u{2000}', '\u{200a}', '\u{200b}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}',
        '\u{3000}', '\u{feff}',
    ]
    .iter()
    .flat_map(|c| [format!("a{c}b"), format!("{c}x{c}"), c.to_string()])
    .collect();
    inputs.extend(
        [
            "Team Alpha",
            "İstanbul",
            "\u{212a}elvin",
            "ΣΑΣ",
            "--a//b--",
            "a/ /b",
            "",
            "../x",
        ]
        .map(str::to_owned),
    );
    let mut cases: Vec<Value> = inputs
        .iter()
        .map(|f| json!({"fn": "guestNoteFolders", "folders": [f]}))
        .collect();
    let guest = json!({"fn": "hybrid", "knowledge": {"kind": "space", "workspaceId": W_SPACE,
        "guest": {"folders": ["a\u{85}b"], "filesRoot": FILES_ROOT}},
        "query": "guest invoice", "vector": [1, 0, 0, 0], "limit": 10});
    cases.push(guest.clone());
    let expected = node(&pg, &cases);

    for (i, input) in inputs.iter().enumerate() {
        let slug = octipus_rag::slugify(input);
        let got: Vec<String> = Some(slug).filter(|s| !s.is_empty()).into_iter().collect();
        assert_eq!(json!(got), expected[i], "slugify({input:?})");
    }
    let mut want = expected[inputs.len()].clone();
    normalise(&mut want, false);
    let mut got = rust(&db, &guest).await;
    normalise(&mut got, false);
    assert_eq!(got, want, "guest a<NEL>b search");
    let sources: Vec<_> = got
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["sourceId"].clone())
        .collect();
    assert!(
        sources.contains(&json!(format!("note:{NOTE_AB}"))),
        "{sources:?}"
    );
    assert!(
        !sources.contains(&json!(format!("note:{NOTE_A_B}"))),
        "{sources:?}"
    );
}

/// Diagnostic benchmark: isolate setup and warm-up from measured SQL work.
/// No wall-clock pass threshold; correctness remains deterministic on busy hosts.
#[tokio::test]
async fn benchmark_hybrid_retrieval_on_fixed_corpus() {
    let (_pg, db) = seeded().await;
    let op = ops().remove(0);
    let ids = |v: Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let expected = ids(rust(&db, &op).await);
    assert!(!expected.is_empty());
    let mut samples = Vec::new();
    for _ in 0..20 {
        let start = std::time::Instant::now();
        let result = rust(&db, &op).await;
        samples.push(start.elapsed());
        assert_eq!(ids(result), expected);
    }
    samples.sort_unstable();
    println!(
        "RAG hybrid benchmark: 14 rows, 20 warm queries; p50={:?}, p95={:?}",
        samples[9], samples[18]
    );
}
