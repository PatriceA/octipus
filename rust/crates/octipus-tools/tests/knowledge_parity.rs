//! Knowledge tool parity: the same calls run through Node's handlers
//! (tests/knowledge-peer.ts, src/tools/knowledge/index.ts) and through
//! [`octipus_tools::Knowledge`], each against its own copy of one migrated
//! and seeded database, with the product docs read from
//! `fixtures/knowledge-docs`. Answers and the resulting `embeddings`,
//! `cleanup_audit_log` and `knowledge_links` rows must be equal, with fresh
//! times masked and new ids numbered by first appearance across answers and
//! rows together. Both capability states run: `embedding` on (Node's query
//! embedding fails, as Rust has none, so both rank keyword-only) and off
//! (the gated functions refuse before their arguments are checked).
//! `fixtures/knowledge.json` is Node's result, recorded with
//! `RECORD_KNOWLEDGE_FIXTURE=1`, so the check outlives src/.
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

use octipus_tools::{Knowledge, ToolContext, ToolGroup, call};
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

fn node(url: &str, ops: &[Value], embedding: bool) -> Vec<Value> {
    let root = common::repo();
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/knowledge-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .arg(if embedding { "on" } else { "off" })
        .arg(docs())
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
    let group: Arc<dyn ToolGroup> = Arc::new(Knowledge::new(db.clone(), docs(), embedding));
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
