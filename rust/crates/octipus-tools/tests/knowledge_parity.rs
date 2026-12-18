//! Knowledge tool parity: the same calls run through Node's handlers
//! (tests/knowledge-peer.ts, src/tools/knowledge/index.ts) and through
//! [`octipus_tools::Knowledge`], each against its own copy of one migrated
//! and seeded database, with the product docs read from
//! `fixtures/knowledge-docs`. Answers and the resulting `embeddings`,
//! `cleanup_audit_log` and `knowledge_links` rows must be equal, with fresh
//! times masked and new ids numbered by first appearance across answers and
//! rows together. Both capability states run: `embedding` on (no model is
//! bound, so the query embedding fails and both rank keyword-only) and off
//! (the gated functions refuse before their arguments are checked).
//! `fixtures/knowledge.json` is Node's result, recorded with
//! `RECORD_KNOWLEDGE_FIXTURE=1`, so the check outlives src/.
//!
//! The vector searches run once more with a fake embedding model on both
//! sides ([`fake_embedding`]; Node's `generateEmbedding` replaced in the
//! peer), recorded in `fixtures/knowledge-vectors.json`.
//!
//! The deliberate fixes (known issue #10: malformed ids and users) are
//! checked by `rust_fixes_node_defects`; the live test asserts that Node
//! still has them.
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

use octipus_tools::{Knowledge, QueryEmbedding, ToolContext, ToolGroup, call};
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "33333333-3333-4333-8333-333333333331";
const N1: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc1";
const N2: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc2";
const N3: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc3";
const P1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const E1: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeee01";
const E9: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeee09";
const E10: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeee10";
const ABSENT: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeee99";

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}');
INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
  ('33333333-3333-4333-8333-333333333331', '11111111-1111-4111-8111-111111111111', 'personal', 'P', 'p', '/w/p'),
  ('33333333-3333-4333-8333-333333333332', NULL, 'shared', 'S', 's', '/w/s');
INSERT INTO documents (id, user_id, filename, original_name, mime_type, size, storage_path) VALUES
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd1', '11111111-1111-4111-8111-111111111111', 'c.pdf', 'c.pdf', 'application/pdf', 1, '/d/c.pdf');
INSERT INTO embeddings (id, user_id, workspace_id, purpose, source_id, content, abstract, embedding, model,
    content_sha256, embedding_version, metadata, created_at, access_count) VALUES
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee01', '11111111-1111-4111-8111-111111111111', NULL, 'note', 'note:cccccccc-cccc-4ccc-8ccc-ccccccccccc1',
   'Invoice payment terms are thirty days after delivery of the goods to the customer.', 'Invoice terms', '[1,0,0,0]', 'fake', md5('e1'), 'fake/4',
   '{"filePath": "/notes/a.md", "language": "markdown"}', '2020-01-01 00:00:00+00', 3),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee02', '11111111-1111-4111-8111-111111111111', NULL, 'note', 'note:cccccccc-cccc-4ccc-8ccc-ccccccccccc2',
   'Invoice reminders go out weekly when an invoice payment is overdue for customers of the shop.', NULL, '[0,1,0,0]', 'fake', md5('e2'), 'fake/4',
   '{}', now() - interval '2 days', 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee03', '11111111-1111-4111-8111-111111111111', NULL, 'document', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd1',
   'Document chunk about invoices from the uploaded contract, with plenty of text to keep it.', NULL, '[0,0,1,0]', 'other', md5('e3'), 'fake/4',
   '{"filePath": "/d/c.pdf"}', now() - interval '10 days', 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee04', '11111111-1111-4111-8111-111111111111', NULL, 'document', 'dddddddd-dddd-4ddd-8ddd-ddddddddddd9',
   'Orphaned chunk of a deleted document, long enough to survive the short-entry pass.', NULL, '[0,0,1,0]', 'fake', md5('e4'), 'fake/4',
   '{}', now() - interval '40 days', 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee05', '11111111-1111-4111-8111-111111111111', NULL, 'ephemeral', 'probe:1',
   'An old ephemeral health probe row that retention removes before the legacy pass.', NULL, '[0,0,0,1]', 'fake', md5('e5'), 'fake/4',
   '{}', '2020-01-01 00:00:00+00', 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee06', '11111111-1111-4111-8111-111111111111', W1_ID, 'message', 'msg:1',
   'short invoice', NULL, '[0,0,0,1]', 'fake', md5('e6'), 'fake/4', '{}', now() - interval '12 hours', 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee07', '11111111-1111-4111-8111-111111111111', NULL, 'knowledge_artifact', 'artifact:1',
   'A cold knowledge artifact nobody read in years, which the LFU axis of retention reaps.', NULL, '[0,0,0,1]', 'fake', md5('e7'), 'fake/4',
   '{}', '2020-01-01 00:00:00+00', 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee08', '11111111-1111-4111-8111-111111111111', NULL, 'note', 'note:x',
   '[link] tiny', NULL, '[0,0,0,1]', 'fake', md5('e8'), 'fake/4', '{}', now(), 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee09', '22222222-2222-4222-8222-222222222222', NULL, 'note', 'note:u2',
   'Invoice for user two about payment, which user one must never see in search.', NULL, '[1,0,0,0]', 'fake', md5('e9'), 'fake/4',
   '{}', now(), 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee10', NULL, NULL, 'document', 'docs/INVOICES.md',
   'Invoice documentation from the bundled manual, readable by everyone and never cleaned.', NULL, '[1,0,0,0]', 'fake', md5('e10'), 'fake/4',
   '{"source": "octipus-docs"}', now(), 0),
  ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeee11', '11111111-1111-4111-8111-111111111111', '33333333-3333-4333-8333-333333333332', 'note', 'note:space',
   'Invoice of the shared space, out of the personal scope entirely.', NULL, '[1,0,0,0]', 'fake', md5('e11'), 'fake/4',
   '{}', now(), 0);
INSERT INTO knowledge_links (id, user_id, workspace_id, from_type, from_id, to_type, to_id, to_ref, link_type, origin, created_at, updated_at) VALUES
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1', '11111111-1111-4111-8111-111111111111', NULL, 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc2', 'n2', 'references', 'wikilink', '2020-01-01', '2020-01-01'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2', '11111111-1111-4111-8111-111111111111', NULL, 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc2', 'memory', 'cccccccc-cccc-4ccc-8ccc-cccccccccc41', 'm1', 'derived_from', 'agent', '2020-01-01', '2020-01-01'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb3', '11111111-1111-4111-8111-111111111111', NULL, 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1', NULL, NULL, 'grace-hopper', 'mentions', 'wikilink', '2020-01-01', '2020-01-01'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb4', '11111111-1111-4111-8111-111111111111', '33333333-3333-4333-8333-333333333331', 'profile', 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1', 'n1', 'references', 'agent', '2020-01-01', '2020-01-01'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb5', '22222222-2222-4222-8222-222222222222', NULL, 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc3', 'n3', 'references', 'agent', '2020-01-01', '2020-01-01'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb6', '11111111-1111-4111-8111-111111111111', '33333333-3333-4333-8333-333333333332', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1', 'note', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc3', 'n3', 'references', 'agent', '2020-01-01', '2020-01-01');
"#;

fn seed() -> String {
    SEED.replace("W1_ID", &format!("'{W1}'"))
}

fn docs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/knowledge-docs")
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/knowledge.json")
}

fn op(user: &str, tool: &str, args: Value) -> Value {
    json!({ "ctx": { "userId": user }, "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    let docs = |args: Value| op(U1, "search_product_docs", args);
    let read = |args: Value| op(U1, "read_product_doc", args);
    let search = |user: &str, args: Value| op(user, "search_knowledge", args);
    let traverse = |user: &str, args: Value| op(user, "traverse_knowledge", args);
    let note = |id: &str| json!({ "entry_type": "note", "entry_id": id });
    vec![
        docs(json!({ "query": "configure models" })),
        docs(json!({ "query": "setup", "limit": 10 })),
        docs(json!({ "query": "the and" })),
        docs(json!({ "query": "  " })),
        docs(json!({ "query": "x", "limit": 11 })),
        docs(json!({ "query": "x", "limit": 2.5 })),
        docs(json!({ "query": "connections" })),
        docs(json!({ "query": "fullwidth WORDS" })),
        docs(json!({ "query": "knowledge search" })),
        docs(json!({ "query": "gateway" })),
        read(json!({ "path": "SETUP_GUIDE.md" })),
        read(json!({ "path": "SETUP_GUIDE.md", "line": 3, "max_lines": 2 })),
        read(json!({ "path": "guides\\connect-mcp.md" })),
        read(json!({ "path": "CHANGELOG.md" })),
        read(json!({ "path": "../Cargo.toml" })),
        read(json!({ "path": "api.md", "max_lines": 121 })),
        read(json!({ "path": "api.md", "line": 50 })),
        op(U1, "knowledge_stats", json!({})),
        op(U2, "knowledge_stats", json!({})),
        op("system", "knowledge_stats", json!({})),
        search(U1, json!({ "query": "invoice", "mode": "keyword" })),
        search(U1, json!({ "query": "invoice" })),
        search(U1, json!({ "query": "invoice", "mode": "semantic" })),
        search(U1, json!({ "query": "invoice payment", "mode": "graph" })),
        search(
            U1,
            json!({ "query": "invoice", "mode": "keyword", "purpose": "document" }),
        ),
        search(U1, json!({ "query": "zebra" })),
        search(U1, json!({ "query": "zebra", "min_similarity": 0.125 })),
        search(U1, json!({ "query": "invoice", "limit": 1 })),
        search(U2, json!({ "query": "invoice" })),
        search(U1, json!({})),
        op(U1, "read_knowledge", json!({ "id": ABSENT })),
        op(U1, "read_knowledge", json!({ "id": "bad" })),
        op(U1, "read_knowledge", json!({ "id": E9 })),
        op(U1, "read_knowledge", json!({ "id": E1 })),
        op(U1, "read_knowledge", json!({ "id": E10 })),
        op(U1, "verify_knowledge", json!({ "ids": [E1, E1, E9] })),
        op(U1, "verify_knowledge", json!({ "ids": [] })),
        op(U1, "verify_knowledge", json!({ "ids": "x" })),
        op(U1, "verify_knowledge", json!({ "ids": [E10] })),
        traverse(U1, note(N1)),
        traverse(
            U1,
            json!({ "entry_type": "note", "entry_id": N1, "direction": "out" }),
        ),
        traverse(
            U1,
            json!({ "entry_type": "note", "entry_id": N1, "hops": 1 }),
        ),
        traverse(
            U1,
            json!({ "entry_type": "note", "entry_id": N1, "link_types": "derived_from, references" }),
        ),
        traverse(
            U1,
            json!({ "entry_type": "note", "entry_id": N1, "direction": "sideways" }),
        ),
        traverse(
            U1,
            json!({ "entry_type": "profile", "entry_id": P1, "direction": "in" }),
        ),
        traverse(U2, note(N1)),
        op(U1, "get_backlinks", json!({ "ref": "Grace Hopper" })),
        op(
            U1,
            "get_backlinks",
            json!({ "entity_type": "note", "entity_id": N1 }),
        ),
        op(U1, "get_backlinks", json!({})),
        op(U1, "get_backlinks", json!({ "entity_type": "note" })),
        op(
            U1,
            "link_knowledge",
            json!({ "from_type": "note", "from_id": N2, "to_ref": "Grace  Hopper" }),
        ),
        op(
            U1,
            "link_knowledge",
            json!({ "from_type": "note", "from_id": N2, "to_ref": "grace hopper", "label": "GH" }),
        ),
        op(
            U1,
            "link_knowledge",
            json!({ "from_type": "note", "from_id": N1, "to_type": "note", "to_id": N3 }),
        ),
        op(
            U1,
            "link_knowledge",
            json!({ "from_type": "note", "from_id": N1, "to_type": "profile", "to_id": P1, "to_ref": "Grace Hopper", "link_type": "mentions" }),
        ),
        op(
            U1,
            "link_knowledge",
            json!({ "from_type": "note", "from_id": N1 }),
        ),
        op(
            U1,
            "link_knowledge",
            json!({ "from_type": "note", "to_ref": "x" }),
        ),
        op(U1, "get_backlinks", json!({ "ref": "grace-hopper" })),
        op(U1, "cleanup_knowledge", json!({ "dry_run": true })),
        op(
            U2,
            "cleanup_knowledge",
            json!({ "dry_run": true, "min_content_length": 100 }),
        ),
        op(U1, "cleanup_knowledge", json!({})),
        op(U1, "cleanup_knowledge", json!({})),
        op(U1, "knowledge_stats", json!({})),
        op(U1, "nope", json!({})),
    ]
}

/// The calls made with the `embedding` capability off.
fn off_ops() -> Vec<Value> {
    vec![
        op(U1, "knowledge_stats", json!({})),
        op(U1, "search_knowledge", json!({})),
        op(U1, "read_knowledge", json!({ "id": E1 })),
        op(U1, "index_file", json!({ "path": "/etc/passwd" })),
        op(U1, "index_directory", json!({})),
        op(U1, "cleanup_knowledge", json!({})),
        op(U1, "verify_knowledge", json!({ "ids": [E1] })),
        op(U1, "search_product_docs", json!({ "query": "gateway" })),
        op(U1, "get_backlinks", json!({ "ref": "n2" })),
    ]
}

/// Calls where Rust deliberately differs from Node: `(op, Rust's answer)`.
fn fixed() -> Vec<(Value, Value)> {
    vec![
        (
            op(U1, "verify_knowledge", json!({ "ids": ["bad"] })),
            json!({ "result": { "verified": 0, "missing": 1, "message": "No entries matched those ids — nothing was changed." } }),
        ),
        (
            op(
                U1,
                "traverse_knowledge",
                json!({ "entry_type": "note", "entry_id": "bad" }),
            ),
            json!({ "result": { "reached": [], "count": 0 } }),
        ),
        (
            op(
                U1,
                "get_backlinks",
                json!({ "entity_type": "note", "entity_id": "bad" }),
            ),
            json!({ "result": { "backlinks": [] } }),
        ),
        (
            op("system", "get_backlinks", json!({ "ref": "n2" })),
            json!({ "error": "Knowledge access needs a signed-in user (got \"system\"); the knowledge base is per user" }),
        ),
        (
            op(
                U1,
                "link_knowledge",
                json!({ "from_type": "note", "from_id": "bad", "to_ref": "x" }),
            ),
            json!({ "error": "from_id must be an entity UUID, got \"bad\"." }),
        ),
        (
            op(
                U1,
                "link_knowledge",
                json!({ "from_type": "note", "from_id": N1, "to_id": "bad", "to_ref": "target" }),
            ),
            json!({ "error": "to_id must be an entity UUID, got \"bad\"." }),
        ),
    ]
}

/// Fresh times masked, seeded (2020) kept; each new id becomes `<new N>` in
/// order of first appearance within `v` (mask answers and rows as ONE document).
fn mask(v: &Value) -> Value {
    let iso = fancy_regex::Regex::new(r"20(?!20-)\d\d-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z").unwrap();
    let pg =
        fancy_regex::Regex::new(r"20(?!20-)\d\d-\d\d-\d\d \d\d:\d\d:\d\d(\.\d+)?\+00").unwrap();
    let id = fancy_regex::Regex::new(
        r"(?!(?:11111111|22222222|33333333|aaaaaaaa|bbbbbbbb|cccccccc|dddddddd|eeeeeeee)-)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
    )
    .unwrap();
    let text = v.to_string();
    let text = iso.replace_all(&text, "<time>");
    let text = pg.replace_all(&text, "<time>");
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

/// The fake embedding model: a 4-dimension vector from keywords, the same
/// as `fakeEmbedding` in knowledge-peer.ts.
fn fake_embedding(text: &str) -> Vec<f64> {
    let t = text.to_lowercase();
    let has = |k: &str| if t.contains(k) { 1.0 } else { 0.0 };
    vec![has("invoice"), has("remind"), has("contract"), 0.25]
}

/// The searches that rank by the query vector.
fn vector_ops() -> Vec<Value> {
    let search = |user: &str, mut args: Value| {
        args["limit"] = json!(20);
        op(user, "search_knowledge", args)
    };
    vec![
        search(U1, json!({ "query": "invoice", "mode": "semantic" })),
        search(
            U1,
            json!({ "query": "invoice reminder", "mode": "semantic" }),
        ),
        search(
            U1,
            json!({ "query": "contract", "mode": "semantic", "min_similarity": 0.5 }),
        ),
        search(U1, json!({ "query": "zebra", "mode": "semantic" })),
        search(U2, json!({ "query": "invoice", "mode": "semantic" })),
        search(U1, json!({ "query": "invoice" })),
        search(U1, json!({ "query": "invoice reminder" })),
        search(U1, json!({ "query": "zebra", "min_similarity": 0.1 })),
        search(U1, json!({ "query": "invoice payment", "mode": "graph" })),
        search(
            U1,
            json!({ "query": "invoice", "mode": "semantic", "purpose": "document" }),
        ),
    ]
}

/// The answers with their hits sorted by id. The seed holds equal vectors
/// (e1/e10, e5–e8): the vector leg's order over equal distances is not
/// stable in Node or in Rust, so neither is the order of tied hits. The
/// limit (20) covers every row, so the set of hits and their similarities
/// are; the ranking SQL itself is octipus-rag's, checked there.
fn unordered(answers: Value) -> Value {
    let mut out = answers;
    for answer in out.as_array_mut().unwrap() {
        if let Some(hits) = answer["result"]["results"].as_array_mut() {
            hits.sort_by_key(|h| h["id"].to_string());
        }
    }
    out
}

/// The fixture's stand-in for the `ageDays` of a row seeded on 2020-01-01.
const SEEDED_AGE: &str = "<days since 2020-01-01>";

/// The `ageDays` Node and Rust report at `at` for a row seeded on
/// 2020-01-01T00:00Z: JS `Math.round` of the elapsed days, so it steps at
/// 12:00 UTC, not at midnight.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn seeded_age(at: chrono::DateTime<chrono::Utc>) -> i64 {
    let seed = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z").unwrap();
    ((at - seed.to_utc()).num_milliseconds() as f64 / 86_400_000.0 + 0.5).floor() as i64
}

/// `ageDays` of a seeded row grows each day, so a recording made yesterday
/// would no longer match. Replaces it with [`SEEDED_AGE`] only when it equals
/// the age a 2020-01-01 row has between `from` and `to` (the run's window); a
/// wrong age, and `stale`, stay as they are and fail the comparison.
fn mask_seeded_age(
    mut v: Value,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Value {
    let expected = seeded_age(from)..=seeded_age(to);
    if let Some(answers) = v.as_array_mut() {
        for answer in answers {
            let Some(hits) = answer
                .pointer_mut("/result/results")
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            for hit in hits {
                if hit["ageDays"]
                    .as_i64()
                    .is_some_and(|d| expected.contains(&d))
                {
                    hit["ageDays"] = json!(SEEDED_AGE);
                }
            }
        }
    }
    v
}

fn vectors_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/knowledge-vectors.json")
}

fn node(url: &str, ops: &[Value], embedding: bool) -> Vec<Value> {
    node_with(url, ops, embedding, false)
}

fn node_with(url: &str, ops: &[Value], embedding: bool, fake: bool) -> Vec<Value> {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/knowledge-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .arg(if embedding { "on" } else { "off" })
        .arg(docs())
        .args(fake.then_some("fake"))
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
        "knowledge peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust(db: &PgPool, ops: &[Value], embedding: bool) -> Vec<Value> {
    rust_with(db, ops, Knowledge::new(db.clone(), docs(), embedding)).await
}

async fn rust_with(db: &PgPool, ops: &[Value], group: Knowledge) -> Vec<Value> {
    let _ = db;
    let group: Arc<dyn ToolGroup> = Arc::new(group);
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

/// Exercise the `FileIndexer` hook with a real database and a deterministic
/// embedder. Replacing a file must replace its chunks, preserve another
/// owner's rows of the same source, and retain the path/model metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_indexing_replaces_owned_chunks_without_deleting_another_users_source() {
    use octipus_tools::knowledge::FileIndexer;
    use octipus_tools::workspace_fs::WorkspaceConfig;
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
        .execute(&db)
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{U1}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    let path = files.join("guide.md");
    let source = path.to_str().unwrap();
    std::fs::write(&path, "# Original\n\nOriginal document body.").unwrap();
    sqlx::query("INSERT INTO embeddings (user_id, purpose, source_id, content, embedding, model, content_sha256, embedding_version) VALUES ($1::uuid, 'document', $2, 'other owner', '[1,0,0,0]'::vector, 'fake', 'sentinel', 'fake/4')")
        .bind(U2).bind(source).execute(&db).await.unwrap();
    let make_group = || {
        Knowledge::new(db.clone(), PathBuf::new(), true)
            .with_workspace(WorkspaceConfig {
                root_path: root.path().to_str().unwrap().into(),
                additional_paths: vec![],
                session_folders: true,
            })
            .with_indexer(FileIndexer {
                model: octipus_rag::EmbeddingModel {
                    model_id: "fake".into(),
                    ..Default::default()
                },
                embed: Arc::new(|texts| {
                    Box::pin(async move {
                        texts
                            .into_iter()
                            .map(|_| Ok(vec![1.0, 0.0, 0.0, 0.0]))
                            .collect()
                    })
                }),
                summarize: None,
            })
    };
    let call_index = || vec![op(U1, "index_file", json!({"path": "guide.md"}))];
    let first = rust_with(&db, &call_index(), make_group()).await;
    assert_eq!(first[0]["result"]["indexed"], true, "{first:?}");
    assert_eq!(first[0]["result"]["chunks"], 1, "{first:?}");
    assert_eq!(first[0]["result"]["path"], source);
    std::fs::write(&path, "# Replacement\n\nReplacement document body.").unwrap();
    let started = std::time::Instant::now();
    for _ in 0..5 {
        let answer = rust_with(&db, &call_index(), make_group()).await;
        assert_eq!(answer[0]["result"]["chunks"], 1, "{answer:?}");
    }
    eprintln!(
        "5 isolated file re-index calls: {:?} (observational)",
        started.elapsed()
    );
    let stored: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT user_id::text, content, model, metadata ->> 'filePath', metadata ->> 'language' FROM embeddings WHERE source_id = $1 AND user_id = $2::uuid")
        .bind(source).bind(U1).fetch_all(&db).await.unwrap();
    assert_eq!(
        stored.len(),
        1,
        "re-index must replace, not append: {stored:?}"
    );
    assert_eq!(
        stored[0],
        (
            U1.into(),
            "# Replacement\n\nReplacement document body.".into(),
            "fake".into(),
            source.into(),
            "markdown".into()
        )
    );
    let other: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM embeddings WHERE source_id = $1 AND user_id = $2::uuid",
    )
    .bind(source)
    .bind(U2)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(other, vec!["other owner"]);
    db.close().await;
}

/// The rows the group writes (access counts left out: `recordAccess` is
/// fire-and-forget on both sides).
async fn rows(db: &PgPool) -> Value {
    let q = |sql: &'static str| async move {
        sqlx::query_scalar::<_, String>(sql)
            .fetch_all(db)
            .await
            .unwrap()
    };
    json!({
        "embeddings": q("SELECT concat_ws(' | ', id::text, purpose, last_verified_at IS NOT NULL) FROM embeddings ORDER BY id").await,
        "cleanups": q("SELECT concat_ws(' | ', coalesce(user_id::text, '-'), coalesce(workspace_id::text, '-'), triggered_by, dry_run,
                max_age_days, min_content_length, orphaned_documents, stale_agent_outputs, short_entries, duplicates,
                total_removed, total_before, total_after, duration_ms IS NOT NULL)
            FROM cleanup_audit_log ORDER BY created_at, total_before DESC").await,
        "links": q("SELECT concat_ws(' | ', id::text, user_id::text, coalesce(workspace_id::text, '-'), from_type, from_id::text,
                coalesce(to_type, '-'), coalesce(to_id::text, '-'), to_ref, link_type, coalesce(label, '-'), origin,
                coalesce(confidence::text, '-'), coalesce(created_by_agent_id, '-'), updated_at > '2020-12-31')
            FROM knowledge_links ORDER BY created_at, id").await,
    })
}

/// One seeded database per side, copied from the migrated one.
async fn databases(url: &str, pool: PgPool) -> (String, String) {
    databases_at(url, pool, None).await
}

/// [`databases`], with SQL `now()` frozen at `at` when given: a `public.now()`
/// shadows `pg_catalog.now()` through the database's `search_path`, so the
/// seed's relative rows and the `ageDays` both sides compute (in SQL) see the
/// same controlled instant. Test-only clock control; no product code involved.
async fn databases_at(
    url: &str,
    pool: PgPool,
    at: Option<chrono::DateTime<chrono::Utc>>,
) -> (String, String) {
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
        if at.is_some() {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER DATABASE {name} SET search_path = public, pg_catalog"
            )))
            .execute(&admin)
            .await
            .unwrap();
        }
        let db = PgPool::connect(&url.replace("/octipus", &format!("/{name}")))
            .await
            .unwrap();
        if let Some(at) = at {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE FUNCTION public.now() RETURNS timestamptz LANGUAGE sql STABLE \
                 AS $$ SELECT '{}'::timestamptz $$",
                at.to_rfc3339()
            )))
            .execute(&db)
            .await
            .unwrap();
            let frozen: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT now() = '{}'::timestamptz AND pg_catalog.now() <> now()",
                at.to_rfc3339()
            )))
            .fetch_one(&db)
            .await
            .unwrap();
            assert!(frozen, "{name}: SQL clock not frozen at {at}");
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
            .execute(&db)
            .await
            .unwrap();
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
            .expect("fixtures/knowledge.json (record with RECORD_KNOWLEDGE_FIXTURE=1)"),
    )
    .unwrap()
}

/// The whole run on one side: capability on, then off.
async fn run_rust(db: &PgPool) -> Value {
    let on = rust(db, &ops(), true).await;
    let off = rust(db, &off_ops(), false).await;
    mask(&json!({ "on": on, "off": off, "rows": rows(db).await }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ops();

    let node_on = node(&node_url, &ops, true);
    let node_off = node(&node_url, &off_ops(), false);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = mask(&json!({ "on": node_on, "off": node_off, "rows": rows(&node_db).await }));

    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let rust_got = run_rust(&rust_db).await;

    assert_eq!(got["on"].as_array().unwrap().len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["on"][i], got["on"][i],
            "op {i} differs from Node: {op}"
        );
    }
    for (i, op) in off_ops().iter().enumerate() {
        assert_eq!(
            rust_got["off"][i], got["off"][i],
            "off op {i} differs from Node: {op}"
        );
    }
    assert_eq!(rust_got["rows"], got["rows"], "the rows differ");

    // Node still has #10: the fixed calls throw Drizzle's query there.
    let (defects, _): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    let before = rows(&node_db).await;
    for (i, answer) in node(&node_url, &defects, true).iter().enumerate() {
        let err = answer["error"].as_str().unwrap_or_default();
        assert!(err.starts_with("Failed query"), "defect {i}: {answer}");
    }
    assert_eq!(rows(&node_db).await, before, "Node wrote on a failed call");

    if std::env::var_os("RECORD_KNOWLEDGE_FIXTURE").is_some() {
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
    assert_eq!(run_rust(&db).await, recorded());
}

fn fake_group(db: &PgPool) -> Knowledge {
    let embed: Arc<QueryEmbedding> =
        Arc::new(|q: String| Box::pin(async move { Ok(fake_embedding(&q)) }));
    Knowledge::new(db.clone(), docs(), true).with_query_embedding(embed)
}

/// Semantic, hybrid and graph searches rank by a real query vector as Node's
/// do (item 76d00f06).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vector_searches_match_node_with_a_fake_embedding_model() {
    vector_node_parity(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vector_searches_match_the_recorded_fixture() {
    vector_fixture_replay(None).await;
}

/// Two SQL clocks frozen years apart, on either side of the noon step of
/// `Math.round`: both live vector tests pass against the one fixture, with
/// no re-recording.
const CONTROLLED_DATES: [&str; 2] = ["2026-12-12T11:59:59Z", "2031-03-01T12:00:00Z"];

fn controlled(date: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(date).unwrap().to_utc()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vector_searches_match_node_on_two_controlled_dates() {
    for date in CONTROLLED_DATES {
        vector_node_parity(Some(controlled(date))).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vector_searches_match_the_recorded_fixture_on_two_controlled_dates() {
    for date in CONTROLLED_DATES {
        vector_fixture_replay(Some(controlled(date))).await;
    }
}

/// The run's `[from, to]` window: the frozen instant, or the wall clock around `run`.
fn window(at: Option<chrono::DateTime<chrono::Utc>>) -> impl Fn() -> chrono::DateTime<chrono::Utc> {
    move || at.unwrap_or_else(chrono::Utc::now)
}

/// With a frozen clock, the answers masked as of the other controlled date
/// must not match: the seeded ages really came from the frozen SQL clock.
fn assert_other_date_rejected(
    at: Option<chrono::DateTime<chrono::Utc>>,
    raw: &Value,
    recorded: &Value,
) {
    let Some(at) = at else { return };
    for other in CONTROLLED_DATES
        .map(controlled)
        .into_iter()
        .filter(|d| *d != at)
    {
        assert_ne!(
            &mask_seeded_age(raw.clone(), other, other),
            recorded,
            "{at}: ages also match {other}"
        );
    }
}

async fn vector_node_parity(at: Option<chrono::DateTime<chrono::Utc>>) {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases_at(&url, pool, at).await;
    let ops = vector_ops();
    let now = window(at);
    let from = now();
    let node_raw = unordered(mask(&Value::Array(node_with(&node_url, &ops, true, true))));
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let rust_raw = unordered(mask(&Value::Array(
        rust_with(&rust_db, &ops, fake_group(&rust_db)).await,
    )));
    let to = now();
    let got = mask_seeded_age(node_raw.clone(), from, to);
    let rust_got = mask_seeded_age(rust_raw.clone(), from, to);
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(rust_got[i], got[i], "vector op {i} differs from Node: {op}");
    }
    if at.is_none() && std::env::var_os("RECORD_KNOWLEDGE_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&got).unwrap();
        std::fs::write(vectors_fixture(), format!("{text}\n")).unwrap();
    }
    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(vectors_fixture()).unwrap()).unwrap();
    assert_eq!(
        recorded, got,
        "Node no longer gives the recorded vector answers (clock {at:?})"
    );
    assert_other_date_rejected(at, &node_raw, &recorded);
    assert_other_date_rejected(at, &rust_raw, &recorded);
    rust_db.close().await;
}

async fn vector_fixture_replay(at: Option<chrono::DateTime<chrono::Utc>>) {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases_at(&url, pool, at).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let now = window(at);
    let from = now();
    let raw = unordered(mask(&Value::Array(
        rust_with(&db, &vector_ops(), fake_group(&db)).await,
    )));
    let got = mask_seeded_age(raw.clone(), from, now());
    let recorded: Value = serde_json::from_str(
        &std::fs::read_to_string(vectors_fixture())
            .expect("fixtures/knowledge-vectors.json (record with RECORD_KNOWLEDGE_FIXTURE=1)"),
    )
    .unwrap();
    assert_eq!(got, recorded, "clock {at:?}");
    assert_other_date_rejected(at, &raw, &recorded);
    // A real ranking, not the keyword fallback: some semantic answer has hits.
    assert!(
        recorded[0]["result"]["results"]
            .as_array()
            .is_some_and(|r| !r.is_empty())
    );
    db.close().await;
}

/// A failed or empty embedding must retain Node's degraded search behavior:
/// semantic returns no hits; hybrid/graph retain keyword retrieval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_and_empty_query_embeddings_keep_node_fallbacks() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let mut ops = vector_ops();
    ops.push(op(
        U1,
        "search_knowledge",
        json!({ "query": "invoice", "mode": "keyword", "limit": 20 }),
    ));
    let expected = unordered(mask(&Value::Array(node(&node_url, &ops, true))));
    assert_eq!(expected[0]["result"]["results"], json!([]));
    assert!(
        !expected[5]["result"]["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let db = PgPool::connect(&rust_url).await.unwrap();
    for empty in [false, true] {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let group =
            Knowledge::new(db.clone(), docs(), true).with_query_embedding(Arc::new(move |query| {
                seen.lock().unwrap().push(query);
                Box::pin(async move {
                    if empty {
                        Ok(Vec::new())
                    } else {
                        Err("model offline".into())
                    }
                })
            }));
        let got = unordered(mask(&Value::Array(rust_with(&db, &ops, group).await)));
        assert_eq!(got, expected, "empty embedding: {empty}");
        let queries: Vec<_> = ops[..ops.len() - 1]
            .iter()
            .map(|op| op["args"]["query"].as_str().unwrap())
            .collect();
        assert_eq!(*calls.lock().unwrap(), queries);
    }
}

/// Known issue #10, and nothing written by a refused call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_fixes_node_defects() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let before = rows(&db).await;
    let (ops, expected): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    assert_eq!(rust(&db, &ops, true).await, expected);
    assert_eq!(rows(&db).await, before, "a refused call wrote");

    // A mixed request must not mark another user's rows, shared-space rows,
    // or the globally readable manual as verified. Duplicates and malformed
    // IDs count as missing rather than multiplying the affected-row count.
    let answers = rust(
        &db,
        &[op(
            U1,
            "verify_knowledge",
            json!({ "ids": [
            E1, E1, E9, E10, "eeeeeeee-eeee-4eee-8eee-eeeeeeeeee11", "bad"
        ] }),
        )],
        true,
    )
    .await;
    assert_eq!(
        answers,
        vec![json!({"result": {
            "verified": 1, "missing": 5,
            "message": "1 entry is now marked verified as of today."
        }})]
    );
    let verified: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM embeddings WHERE last_verified_at IS NOT NULL ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(verified, [E1]);

    // Review fix: out-of-range cleanup dates answer an error before any
    // delete, from the argument and from a stored retention policy alike.
    let before = rows(&db).await;
    let bad = |days: f64| op(U1, "cleanup_knowledge", json!({ "max_age_days": days }));
    let refused = json!({ "error": "Invalid time value" });
    assert_eq!(
        rust(
            &db,
            &[bad(1e300), bad(-1e300), bad(9.2e18), bad(3e6), bad(-3e6)],
            true
        )
        .await,
        vec![refused.clone(); 5]
    );
    sqlx::query("UPDATE retention_policies SET max_age_days = -1000")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE retention_policies SET lfu_min_access = 1, lfu_min_age_days = 2147483647
         WHERE purpose = (SELECT max(purpose) FROM retention_policies)",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        rust(&db, &[op(U1, "cleanup_knowledge", json!({}))], true).await,
        vec![refused]
    );
    assert_eq!(rows(&db).await, before, "a refused cleanup wrote");
}

/// The fixture exercises every outcome the test claims to cover.
#[test]
fn fixture_is_not_degenerate() {
    let text = recorded().to_string();
    for needle in [
        "Setup guide",
        "SETUP_GUIDE.md",
        "Documentation result limit must be between 1 and 10.",
        "Choose a bundled documentation file",
        "Knowledge access needs a signed-in user",
        "Invoice terms",
        "No knowledge above similarity 0.35",
        "No knowledge above similarity 0.13",
        "linked",
        "Knowledge entry not found.",
        "/notes/a.md",
        "1 entry is now marked verified",
        "viaEdgeId",
        "get_backlinks requires either ref",
        "link_knowledge requires either to_id or to_ref",
        "Missing required parameter",
        "Would remove",
        "Knowledge base is clean",
        "Search & memory is not configured",
        "<new 1>",
        "<time>",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

/// A closed pool: database failures answer a plain message, never SQL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_failures_never_expose_queries() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    let calls = vec![
        op(U1, "knowledge_stats", json!({})),
        op(
            U1,
            "search_knowledge",
            json!({ "query": "secret-term", "mode": "keyword" }),
        ),
        op(U1, "read_knowledge", json!({ "id": E1 })),
        op(U1, "verify_knowledge", json!({ "ids": [E1] })),
        op(U1, "cleanup_knowledge", json!({})),
        op(
            U1,
            "link_knowledge",
            json!({ "from_type": "note", "from_id": N1, "to_ref": "secret-ref" }),
        ),
        op(U1, "get_backlinks", json!({ "ref": "secret-ref" })),
        op(
            U1,
            "traverse_knowledge",
            json!({ "entry_type": "note", "entry_id": N1 }),
        ),
    ];
    assert_eq!(
        rust(&db, &calls, true).await,
        vec![json!({ "error": "Knowledge query failed." }); calls.len()]
    );
}

/// The seeded-age mask across controlled UTC dates: the fixture matches on
/// any day, a wrong age or `stale` flag still differs.
#[test]
fn seeded_age_mask_follows_the_calendar_and_rejects_wrong_ages() {
    let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().to_utc();
    let answer = |age: i64, stale: bool| {
        json!([{ "result": { "results": [
            { "id": "seeded", "ageDays": age, "stale": stale },
            { "id": "fresh", "ageDays": 10, "stale": false }
        ] } }])
    };
    let fixture = json!([{ "result": { "results": [
        { "id": "seeded", "ageDays": SEEDED_AGE, "stale": true },
        { "id": "fresh", "ageDays": 10, "stale": false }
    ] } }]);
    let (dec12, dec13) = (at("2026-12-12T10:00:00Z"), at("2026-12-13T10:25:00Z"));
    assert_eq!(seeded_age(dec12), 2537);
    assert_eq!(seeded_age(dec13), 2538);
    // Math.round: the age steps at noon UTC.
    assert_eq!(seeded_age(at("2026-12-12T11:59:59Z")), 2537);
    assert_eq!(seeded_age(at("2026-12-12T12:00:00Z")), 2538);
    // Each day's true age matches the one fixture.
    assert_eq!(mask_seeded_age(answer(2537, true), dec12, dec12), fixture);
    assert_eq!(mask_seeded_age(answer(2538, true), dec13, dec13), fixture);
    // A run across the noon step accepts either side of it.
    let (before, after) = (at("2026-12-12T11:59:00Z"), at("2026-12-12T12:01:00Z"));
    assert_eq!(mask_seeded_age(answer(2537, true), before, after), fixture);
    assert_eq!(mask_seeded_age(answer(2538, true), before, after), fixture);
    // Yesterday's age, a day too many, a fresh-looking age or a lost stale flag fail.
    for wrong in [
        answer(2537, true),
        answer(2539, true),
        answer(0, true),
        answer(2538, false),
    ] {
        assert_ne!(mask_seeded_age(wrong, dec13, dec13), fixture);
    }
}

/// Replay the complete vector transcript at controlled dates, rather than
/// checking only a synthetic hit. Fresh ages and every other field must survive.
#[test]
fn vector_fixture_normalization_preserves_nonvolatile_fields_across_dates() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/knowledge-vectors.json")).unwrap();
    for (date, age) in [
        ("2026-12-12T10:00:00Z", 2537),
        ("2026-12-13T10:00:00Z", 2538),
    ] {
        let at = chrono::DateTime::parse_from_rfc3339(date).unwrap().to_utc();
        let mut live = fixture.clone();
        let mut seeded_hits = 0;
        for answer in live.as_array_mut().unwrap() {
            for hit in answer["result"]["results"].as_array_mut().unwrap() {
                if hit["ageDays"] == SEEDED_AGE {
                    hit["ageDays"] = json!(age);
                    seeded_hits += 1;
                }
            }
        }
        assert_eq!(seeded_hits, 9, "fixture lost seeded-age coverage");
        assert_eq!(mask_seeded_age(live.clone(), at, at), fixture);

        // A bad seeded age or stale flag, wrong identity, score or hit order
        // must still fail the complete transcript comparison on either day.
        for (field, wrong) in [
            ("ageDays", json!(age - 1)),
            ("ageDays", json!(age + 1)),
            ("stale", json!(false)),
            ("id", json!("wrong-entry")),
            ("similarity", json!("0.000")),
        ] {
            let mut mutated = live.clone();
            mutated[0]["result"]["results"][0][field] = wrong;
            assert_ne!(mask_seeded_age(mutated, at, at), fixture, "{date}: {field}");
        }
        let mut reordered = live;
        reordered[0]["result"]["results"]
            .as_array_mut()
            .unwrap()
            .reverse();
        assert_ne!(mask_seeded_age(reordered, at, at), fixture);
    }
}

#[test]
fn seeded_age_rounding_has_millisecond_precision_and_no_midnight_step() {
    for (date, expected) in [
        ("2020-01-01T00:00:00Z", 0),
        ("2020-02-29T11:59:59.999Z", 59),
        ("2020-02-29T12:00:00Z", 60),
        ("2020-03-01T00:00:00Z", 60),
        ("2026-12-12T11:59:59.999Z", 2537),
        ("2026-12-12T12:00:00Z", 2538),
        ("2026-12-12T23:59:59.999Z", 2538),
        ("2026-12-13T00:00:00Z", 2538),
        ("2026-12-12T13:00:00+01:00", 2538),
        ("2027-01-01T00:00:00Z", 2557),
    ] {
        let at = chrono::DateTime::parse_from_rfc3339(date).unwrap().to_utc();
        assert_eq!(seeded_age(at), expected, "{date}");
    }
}

#[test]
fn seeded_age_mask_leaves_invalid_ages_and_error_answers_unchanged() {
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z")
        .unwrap()
        .to_utc();
    for age in [
        Value::Null,
        json!("2538"),
        json!(2538.5),
        json!(-1),
        json!([]),
    ] {
        let answer = json!([{ "result": { "results": [{ "ageDays": age }] } }]);
        assert_eq!(mask_seeded_age(answer.clone(), at, at), answer);
    }
    for answer in [
        json!([{ "error": "model offline" }]),
        json!([{ "result": { "results": [] } }]),
        json!([{ "result": { "results": [{ "id": "missing-age" }] } }]),
    ] {
        assert_eq!(mask_seeded_age(answer.clone(), at, at), answer);
    }
}

mod boundaries {
    //! Knowledge boundaries not covered by the recorded DB-peer transcript.
    //! Each test owns its docs directory; the closed pool proves early refusals
    //! cannot reach SQL. No provider, network, or shared mutable state.
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::fs;
    use std::sync::Arc;
    use std::time::Instant;

    use octipus_tools::middleware::{self, Caller};
    use octipus_tools::permissions::Rules;
    use octipus_tools::product_docs::ProductDocs;
    use octipus_tools::{Knowledge, ToolContext, ToolGroup, call};
    use serde_json::{Map, Value, json};
    use sqlx::PgPool;

    fn manual(text: &str) -> (tempfile::TempDir, ProductDocs) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("guide.md"), text).unwrap();
        let docs = ProductDocs::new(dir.path().into());
        (dir, docs)
    }

    #[test]
    fn search_validates_utf16_length_and_limits() {
        let (_dir, docs) = manual("# Setup\nGateway setup instructions");
        for query in [
            String::new(),
            " \u{feff}\t".into(),
            "x".repeat(501),
            "😀".repeat(251),
        ] {
            assert_eq!(
                docs.search(&json!(query), None).unwrap_err().message(),
                "Use a documentation query between 1 and 500 characters."
            );
        }
        // Exactly 500 UTF-16 units is accepted, even with supplementary characters.
        assert_eq!(
            docs.search(&json!("😀".repeat(250)), None).unwrap(),
            json!([])
        );
        assert_eq!(
            docs.search(&json!("x".repeat(500)), None).unwrap(),
            json!([])
        );
        for limit in [
            json!(0),
            json!(11),
            json!(-1),
            json!(1.5),
            json!("1"),
            Value::Null,
        ] {
            assert_eq!(
                docs.search(&json!("gateway"), Some(&limit))
                    .unwrap_err()
                    .message(),
                "Documentation result limit must be between 1 and 10."
            );
        }
        for limit in [json!(1), json!(10)] {
            assert_eq!(
                docs.search(&json!("gateway"), Some(&limit))
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
        for query in [Value::Null, json!(1), json!([])] {
            assert_eq!(
                docs.search(&query, None).unwrap_err().message(),
                "query.trim is not a function"
            );
        }
    }

    #[test]
    fn read_paginates_crlf_and_handles_eof() {
        let (_dir, docs) = manual("# Guide\r\none\r\ntwo\r\n");
        assert_eq!(
            docs.read(&json!("guide.md"), Some(&json!(2)), Some(&json!(1)))
                .unwrap(),
            json!({"file":"guide.md", "line":2, "totalLines":4, "content":"2: one", "truncated":true})
        );
        assert_eq!(
            docs.read(&json!("guide.md"), Some(&json!(4)), Some(&json!(120)))
                .unwrap(),
            json!({"file":"guide.md", "line":4, "totalLines":4, "content":"4: ", "truncated":false})
        );
        assert_eq!(
            docs.read(&json!("guide.md"), Some(&json!(999)), None)
                .unwrap(),
            json!({"file":"guide.md", "line":999, "totalLines":4, "content":"", "truncated":false})
        );
        for (line, max) in [
            (json!(0), json!(1)),
            (json!(-1), json!(1)),
            (json!(1.5), json!(1)),
            (json!(1), json!(0)),
            (json!(1), json!(121)),
            (json!("1"), json!(60)),
            (Value::Null, json!(60)),
        ] {
            assert_eq!(
                docs.read(&json!("guide.md"), Some(&line), Some(&max))
                    .unwrap_err()
                    .message(),
                "Use a positive start line and 1–120 lines."
            );
        }
    }

    #[test]
    fn read_and_search_cap_long_output() {
        let (_dir, docs) = manual(&format!("# Gateway\n{}", "x".repeat(25_000)));
        let read = docs.read(&json!("guide.md"), None, None).unwrap();
        assert_eq!(read["content"].as_str().unwrap().len(), 24_000);
        assert_eq!(read["truncated"], true);
        let hits = docs.search(&json!("gateway"), None).unwrap();
        assert_eq!(hits[0]["excerpt"].as_str().unwrap().len(), 1800);
    }

    #[test]
    fn search_deduplicates_tokens_and_limits_hits_per_file() {
        let (_dir, docs) = manual(
            "# Manual\n## Gateway alpha\nalpha\n## Gateway beta\nbeta\n## Gateway gamma\ngamma",
        );
        let hits = docs.search(&json!("gateway"), Some(&json!(10))).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 2);
        assert_eq!(hits[0]["heading"], "Gateway alpha");
        assert_eq!(hits[1]["heading"], "Gateway beta");
        assert_eq!(
            docs.search(&json!("gateway gateway"), Some(&json!(10)))
                .unwrap(),
            hits
        );
        assert_eq!(
            docs.search(&json!("the and what"), None).unwrap(),
            json!([])
        );
        assert_eq!(docs.search(&json!("nonexistent"), None).unwrap(), json!([]));
    }

    #[test]
    fn scan_only_allows_bundled_docs_and_normalizes_read_separators() {
        let (dir, docs) = manual("# Visible\nneedle");
        for file in [
            "architecture/a.md",
            "guides/deep/a.MD",
            "other/a.md",
            "architecture/generated/a.md",
            "CHANGELOG.md",
            "qa.md",
            "not-markdown.txt",
        ] {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "# Hidden\nneedle").unwrap();
        }
        let hits = docs.search(&json!("needle"), Some(&json!(10))).unwrap();
        let mut files: Vec<_> = hits
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["file"].as_str().unwrap())
            .collect();
        files.sort_unstable();
        assert_eq!(files, ["architecture/a.md", "guide.md", "guides/deep/a.MD"]);
        assert_eq!(
            docs.read(&json!(r"guides\deep\a.MD"), None, None).unwrap()["file"],
            "guides/deep/a.MD"
        );
        for path in [
            "../guide.md",
            "/etc/passwd",
            "other/a.md",
            "architecture/generated/a.md",
            "qa.md",
        ] {
            assert_eq!(
                docs.read(&json!(path), None, None).unwrap_err().message(),
                "Choose a bundled documentation file returned by search_product_docs."
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn scan_never_follows_symlink_files_directories_or_root() {
        use std::os::unix::fs::symlink;
        let (dir, docs) = manual("# Visible\nneedle");
        let (outside, _) = manual("# Outside\nneedle");
        symlink(
            outside.path().join("guide.md"),
            dir.path().join("linked.md"),
        )
        .unwrap();
        symlink(outside.path(), dir.path().join("guides")).unwrap();
        let hits = docs.search(&json!("needle"), None).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["file"], "guide.md");
        assert!(docs.read(&json!("linked.md"), None, None).is_err());
        let root = dir.path().join("root-link");
        symlink(outside.path(), &root).unwrap();
        assert_eq!(
            ProductDocs::new(root)
                .search(&json!("needle"), None)
                .unwrap_err()
                .message(),
            "The bundled documentation directory is missing or is a symbolic link."
        );
    }

    #[test]
    fn file_count_limit_accepts_400_and_refuses_401() {
        let (dir, docs) = manual("# Guide\nneedle");
        for i in 1..400 {
            fs::write(dir.path().join(format!("doc-{i}.md")), "# Guide\nneedle").unwrap();
        }
        assert_eq!(
            docs.search(&json!("needle"), Some(&json!(10)))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            10
        );
        fs::write(dir.path().join("overflow.md"), "# Overflow").unwrap();
        assert_eq!(
            docs.search(&json!("needle"), None).unwrap_err().message(),
            "Bundled documentation exceeds the local search file limit."
        );
    }

    #[test]
    fn file_size_limit_accepts_exact_boundary_and_refuses_one_byte_more() {
        let (dir, docs) = manual("# Guide");
        let path = dir.path().join("guide.md");
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(2 * 1024 * 1024).unwrap();
        assert!(docs.read(&json!("guide.md"), None, None).is_ok());
        file.set_len(2 * 1024 * 1024 + 1).unwrap();
        assert_eq!(
            docs.read(&json!("guide.md"), None, None)
                .unwrap_err()
                .message(),
            "Bundled documentation exceeds the local search size limit."
        );
    }

    #[tokio::test]
    async fn disabled_embedding_refuses_before_validation_or_database_in_both_entry_points() {
        let (dir, _) = manual("# Guide");
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        db.close().await;
        let group: Arc<dyn ToolGroup> =
            Arc::new(Knowledge::new(db.clone(), dir.path().into(), false));
        let expected = json!({"error":"Search & memory is not configured on this install: it needs an embedding model. An admin sets it up on the Topics page. This is not available; do not retry."});
        for name in [
            "knowledge_stats",
            "search_knowledge",
            "read_knowledge",
            "index_file",
            "index_directory",
            "cleanup_knowledge",
            "verify_knowledge",
        ] {
            assert_eq!(
                call(group.as_ref(), name, &Map::new(), &ToolContext::default()).unwrap(),
                expected,
                "call {name}"
            );
            assert_eq!(
                middleware::dispatch(
                    &db,
                    &Rules::defaults(),
                    &group,
                    name,
                    &Map::new(),
                    &Caller::default(),
                    &ToolContext::default()
                )
                .await
                .unwrap(),
                expected,
                "dispatch {name}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_refuses_out_of_range_age_before_database() {
        let (dir, _) = manual("# Guide");
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        db.close().await;
        let group = Arc::new(Knowledge::new(db, dir.path().into(), true));
        let ctx = ToolContext {
            user_id: "11111111-1111-4111-8111-111111111111".into(),
            ..ToolContext::default()
        };
        let error = tokio::task::spawn_blocking(move || {
            call(
                group.as_ref(),
                "cleanup_knowledge",
                json!({"max_age_days": 9_223_372_036_854_775_807_i64})
                    .as_object()
                    .unwrap(),
                &ctx,
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.message(), "Invalid time value");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_space_refuses_database_handlers_but_keeps_bundled_help() {
        let (dir, _) = manual("# Gateway\nSetup instructions");
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        db.close().await;
        let group = Arc::new(Knowledge::new(db.clone(), dir.path().into(), true));
        let ctx = ToolContext {
            in_space: true,
            ..ToolContext::default()
        };
        let args = json!({"query":"gateway", "id":"bad", "ids":["bad"], "from_type":"note",
            "from_id":"bad", "to_ref":"target", "entry_type":"note", "entry_id":"bad"});
        for name in [
            "knowledge_stats",
            "search_knowledge",
            "read_knowledge",
            "verify_knowledge",
            "cleanup_knowledge",
            "link_knowledge",
            "get_backlinks",
            "traverse_knowledge",
        ] {
            let group = Arc::clone(&group);
            let args = args.as_object().unwrap().clone();
            let ctx = ctx.clone();
            let error =
                tokio::task::spawn_blocking(move || call(group.as_ref(), name, &args, &ctx))
                    .await
                    .unwrap()
                    .unwrap_err();
            let expected = if name == "traverse_knowledge" {
                "traverse_knowledge is not available in a shared space: the graph walk is per user. Use get_backlinks instead."
            } else {
                "The knowledge tools are not available in a shared space on this backend yet."
            };
            assert_eq!(error.message(), expected, "{name}");
        }
        // Help remains usable without embeddings or a signed-in personal user.
        let group = Arc::new(Knowledge::new(db, dir.path().into(), false));
        let answer = tokio::task::spawn_blocking(move || {
            call(
                group.as_ref(),
                "search_product_docs",
                json!({"query":"gateway"}).as_object().unwrap(),
                &ctx,
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(answer[0]["file"], "guide.md");
    }

    /// Informational benchmark: no elapsed-time assertion, so host load cannot
    /// make correctness flaky. Run explicitly with --run-ignored ignored-only.
    #[test]
    #[ignore = "informational product-doc search/read benchmark"]
    fn product_docs_search_read_benchmark() {
        let (dir, docs) = manual("# Gateway\n## Setup\nConnect gateway with setup instructions.");
        for i in 0..19 {
            fs::write(
                dir.path().join(format!("manual-{i}.md")),
                "# Gateway\n## Setup\nConnect gateway with setup instructions.",
            )
            .unwrap();
        }
        let start = Instant::now();
        for _ in 0..20 {
            let hits = docs
                .search(&json!("gateway setup"), Some(&json!(10)))
                .unwrap();
            assert_eq!(hits.as_array().unwrap().len(), 10);
            let read = docs.read(&hits[0]["file"], None, None).unwrap();
            assert!(read["content"].as_str().unwrap().contains("Gateway"));
        }
        eprintln!("20 search+read pairs, 20 documents: {:?}", start.elapsed());
    }
}
