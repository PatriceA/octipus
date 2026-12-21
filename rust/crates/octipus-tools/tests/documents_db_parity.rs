//! Documents tool parity on the database: the same calls run through Node's
//! handlers (tests/documents-db-peer.test.ts over the real scoped repository,
//! `readLevel` / `readKnowledge` and `saveExportedDocument`) and through
//! [`octipus_tools::Documents`] over [`PgDocuments`], each against its own
//! copy of one migrated and seeded database and its own documents root.
//! Answers, the `documents` rows (new ids numbered by insertion, fresh times
//! and the storage root masked), the exported files' bytes and the sessions'
//! `protection_level` must be equal.
//!
//! The knowledge search and the renderers are the same stand-ins on both
//! sides (item 4c makes them native). `fixtures/documents-db.json` is Node's
//! result, recorded with `RECORD_DOCUMENTS_DB_FIXTURE=1`, so the check
//! outlives src/.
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

use octipus_tools::documents::{DocumentsHost, KnowledgeHit, PgDocuments, RenderError};
use octipus_tools::{Documents, ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "77777777-7777-4777-8777-777777777771";
const W2: &str = "77777777-7777-4777-8777-777777777772";
const D1: &str = "dddddddd-dddd-4ddd-8ddd-ddddddddddd1";
const D2: &str = "dddddddd-dddd-4ddd-8ddd-ddddddddddd2";
const D3: &str = "dddddddd-dddd-4ddd-8ddd-ddddddddddd3";
const D4: &str = "dddddddd-dddd-4ddd-8ddd-ddddddddddd4";
const D5: &str = "dddddddd-dddd-4ddd-8ddd-ddddddddddd5";
const S1: &str = "55555555-5555-4555-8555-555555555551";
const S2: &str = "55555555-5555-4555-8555-555555555552";
const S3: &str = "55555555-5555-4555-8555-555555555553";
const S4: &str = "55555555-5555-4555-8555-555555555554";
const S5: &str = "55555555-5555-4555-8555-555555555555";
const S6: &str = "55555555-5555-4555-8555-555555555556";
const S7: &str = "55555555-5555-4555-8555-555555555557";

/// W1, W2 personal workspaces of U1; WS shared. D4 lies in the shared one,
/// D5 is U2's; D6 has neither category nor metadata.
const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}');
INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
  ('77777777-7777-4777-8777-777777777771', '11111111-1111-4111-8111-111111111111', 'personal', 'P1', 'p1', '/w/p1'),
  ('77777777-7777-4777-8777-777777777772', '11111111-1111-4111-8111-111111111111', 'personal', 'P2', 'p2', '/w/p2'),
  ('77777777-7777-4777-8777-777777777773', NULL, 'shared', 'S', 's', '/w/s');
INSERT INTO sessions (id, user_id, channel_type, channel_id, protection_level) VALUES
  ('55555555-5555-4555-8555-555555555551', '11111111-1111-4111-8111-111111111111', 'webchat', 'c1', NULL),
  ('55555555-5555-4555-8555-555555555552', '11111111-1111-4111-8111-111111111111', 'webchat', 'c2', NULL),
  ('55555555-5555-4555-8555-555555555553', '11111111-1111-4111-8111-111111111111', 'webchat', 'c3', 3),
  ('55555555-5555-4555-8555-555555555554', '11111111-1111-4111-8111-111111111111', 'webchat', 'c4', NULL),
  ('55555555-5555-4555-8555-555555555555', '11111111-1111-4111-8111-111111111111', 'webchat', 'c5', NULL),
  ('55555555-5555-4555-8555-555555555556', '11111111-1111-4111-8111-111111111111', 'webchat', 'c6', NULL),
  ('55555555-5555-4555-8555-555555555557', '11111111-1111-4111-8111-111111111111', 'webchat', 'c7', NULL);
INSERT INTO documents (id, user_id, workspace_id, filename, original_name, mime_type, size, category,
    ocr_text, summary, status, storage_path, protection_level, metadata, created_at, processed_at) VALUES
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd1', '11111111-1111-4111-8111-111111111111', NULL, 'a', 'a.pdf',
   'application/pdf', 120, 'invoices', 'ocr one', 'first', 'completed', '/d/a', 2,
   '{"pages": 3, "filePath": "/x/a.pdf", "nested": {"b": [1, 2.5, null]}}',
   '2020-01-01 00:00:00.123456+00', '2020-01-01 00:05:00.987654+00'),
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd2', '11111111-1111-4111-8111-111111111111', '77777777-7777-4777-8777-777777777771',
   'b', 'b.txt', 'text/plain', 5, 'contracts', NULL, NULL, 'queued', '/d/b', NULL, '{}',
   '2020-01-02 00:00:00+00', NULL),
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd3', '11111111-1111-4111-8111-111111111111', '77777777-7777-4777-8777-777777777772',
   'c', 'c.txt', 'text/plain', 6, 'invoices', NULL, 'third', 'failed', '/d/c', 3, '{}',
   '2020-01-03 00:00:00+00', NULL),
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd4', '11111111-1111-4111-8111-111111111111', '77777777-7777-4777-8777-777777777773',
   'd', 'd.txt', 'text/plain', 7, 'invoices', NULL, NULL, 'completed', '/d/d', 1, '{}',
   '2020-01-04 00:00:00+00', NULL),
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd5', '22222222-2222-4222-8222-222222222222', NULL,
   'e', 'e.txt', 'text/plain', 8, 'invoices', NULL, NULL, 'completed', '/d/e', 4, '{}',
   '2020-01-05 00:00:00+00', NULL),
  ('dddddddd-dddd-4ddd-8ddd-ddddddddddd6', '11111111-1111-4111-8111-111111111111', NULL,
   'f', 'f.md', 'text/markdown', 9, NULL, 'body', NULL, 'completed', '/d/f', 1, NULL,
   '2020-01-06 00:00:00+00', '2020-01-06 00:00:01+00');
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/documents-db.json")
}

async fn start_pg() -> (common::Pg, String, PgPool) {
    let pg = common::start_pg().await;
    eprintln!("documents test container: {}", pg.0.0);
    pg
}

fn hit(id: &str, source: Option<&str>, content: &str, similarity: f64) -> Value {
    json!({ "id": id, "content": content, "abstract": null, "similarity": similarity,
        "sourceId": source, "metadata": { "filePath": "/x" } })
}

/// The knowledge search's answers by query (the same on both sides).
fn searches() -> Value {
    json!({
        "docs": [
            hit("k1", Some(&format!("doc:{D1}")), "one", 0.9),
            hit("k2", Some("note:n1"), "a note", 0.8),
            hit("k3", Some(&format!("doc:{D3}")), "three", 0.7),
            hit("k4", Some(&format!("doc:{D1}")), "one again", 0.6),
        ],
        "gone": [hit("k5", Some("doc:dddddddd-dddd-4ddd-8ddd-dddddddddd99"), "gone", 0.5)],
        "bad": [hit("k6", Some("doc:not-a-uuid"), "bad", 0.5)],
        "upper": [hit("k7", Some(&format!("doc:{}", D1.to_uppercase())), "upper", 0.5)],
        "low": [hit("k8", Some(&format!("doc:{D1}")), "low", 0.5)],
        "notes": [hit("k9", Some("note:n2"), "only a note", 0.4)],
    })
}

fn op(user: &str, session: &str, workspace: Option<&str>, tool: &str, args: Value) -> Value {
    json!({ "user": user, "session": session, "workspace": workspace, "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    vec![
        // Personal scope without a workspace: every personal row, newest first.
        op(U1, S1, None, "list_documents", json!({})),
        op(U1, S2, Some(W1), "list_documents", json!({ "limit": 2 })),
        // Stored level 3 stays: the session's level is only ever raised.
        op(
            U1,
            S3,
            Some(W1),
            "list_documents",
            json!({ "category": "invoices" }),
        ),
        op(
            U1,
            "not-a-uuid",
            None,
            "list_documents",
            json!({ "status": "failed" }),
        ),
        op(U1, S1, None, "list_documents", json!({ "limit": "2" })),
        op(
            U1,
            S1,
            None,
            "list_documents",
            json!({ "limit": -1, "category": "invoices" }),
        ),
        op(
            U1,
            S1,
            None,
            "list_documents",
            json!({ "limit": true, "status": "queued" }),
        ),
        op(U2, S1, None, "list_documents", json!({})),
        // Another personal workspace: its rows and those without one, not W1's.
        op(U1, "", Some(W2), "list_documents", json!({})),
        op(
            U1,
            S1,
            None,
            "list_documents",
            json!({ "category": "none" }),
        ),
        op(U1, "", None, "get_document", json!({ "id": D1 })),
        op(
            U1,
            S4,
            None,
            "get_document",
            json!({ "id": D1.to_uppercase() }),
        ),
        op(U1, S4, None, "get_document", json!({ "id": D4 })),
        op(U1, S4, None, "get_document", json!({ "id": D5 })),
        op(U1, S4, Some(W1), "get_document", json!({ "id": D3 })),
        op(U1, "", Some(W1), "get_document", json!({ "id": D2 })),
        op(U1, S4, None, "get_document", json!({ "id": "nope" })),
        op(U1, S4, None, "get_document", json!({})),
        op(U1, S5, None, "search_documents", json!({ "query": "docs" })),
        op(U1, S5, None, "search_documents", json!({ "query": "low" })),
        op(U1, S6, None, "search_documents", json!({ "query": "gone" })),
        op(U1, S7, None, "search_documents", json!({ "query": "bad" })),
        op(
            U1,
            S4,
            None,
            "search_documents",
            json!({ "query": "upper" }),
        ),
        op(
            U1,
            S4,
            None,
            "search_documents",
            json!({ "query": "notes" }),
        ),
        op(
            U1,
            S4,
            None,
            "search_documents",
            json!({ "query": "empty" }),
        ),
        op(
            U1,
            S4,
            None,
            "search_documents",
            json!({ "query": "#fail" }),
        ),
        op(
            U1,
            S1,
            Some(W1),
            "export_document",
            json!({ "title": "  Q3: report?  ", "markdown": "# Q3\n\nDone.", "summary": "quarter" }),
        ),
        op(
            U1,
            S1,
            None,
            "export_document",
            json!({ "title": " ", "markdown": "| a |\n|---|\n| 1 |", "format": "XLSX", "summary": 5 }),
        ),
        op(
            U1,
            S1,
            None,
            "export_document",
            json!({ "title": "Ünïcode ✓ <x>", "markdown": "body ✓" }),
        ),
        op(
            U1,
            S1,
            None,
            "export_document",
            json!({ "title": "t", "markdown": "#refuse", "format": "xlsx" }),
        ),
        op(
            U1,
            S1,
            None,
            "export_document",
            json!({ "title": "t", "markdown": "#crash" }),
        ),
        op(
            U1,
            S1,
            None,
            "export_document",
            json!({ "title": "t", "markdown": "x", "format": "pdf" }),
        ),
        op(
            U1,
            S1,
            None,
            "export_document",
            json!({ "title": "t", "markdown": " \n\t" }),
        ),
        op(
            U1,
            S1,
            None,
            "list_documents",
            json!({ "category": "Exports" }),
        ),
    ]
}

fn render(r: &octipus_tools::documents::ExportRequest) -> Result<Vec<u8>, RenderError> {
    if r.markdown.contains("#refuse") {
        return Err(RenderError::Refused(
            "Nothing to export — no tables in the markdown".into(),
        ));
    }
    if r.markdown.contains("#crash") {
        return Err(RenderError::Failed("renderer crashed".into()));
    }
    Ok(if r.format == "docx" {
        format!("docx:{}:{}", r.title, r.markdown)
    } else {
        format!("xlsx:{}", r.markdown)
    }
    .into_bytes())
}

fn host(db: &PgPool, root: &Path, protection_on: bool) -> PgDocuments {
    let seeded = searches();
    PgDocuments::new(
        db.clone(),
        root.to_path_buf(),
        protection_on,
        Box::new(move |_, query, limit| {
            if query == "#fail" {
                return Box::pin(std::future::ready(Err("search backend down".into())));
            }
            let hits: Vec<KnowledgeHit> =
                serde_json::from_value(seeded.get(query).cloned().unwrap_or(json!([]))).unwrap();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Box::pin(std::future::ready(Ok(hits
                .into_iter()
                .take(limit as usize)
                .collect())))
        }),
        Box::new(render),
    )
}

async fn rust(db: &PgPool, root: &Path, protection_on: bool, ops: &[Value]) -> Vec<Value> {
    let host = Arc::new(host(db, root, protection_on));
    let group: Arc<dyn ToolGroup> = Arc::new(Documents::new(Shared(Arc::clone(&host))));
    let mut answers = Vec::new();
    for op in ops {
        let ctx = ToolContext {
            agent_id: "agent-1".into(),
            user_id: op["user"].as_str().unwrap().into(),
            session_id: op["session"].as_str().unwrap().into(),
            workspace_id: op["workspace"].as_str().map(str::to_owned),
            role: "general".into(),
            ..ToolContext::default()
        };
        let (g, tool, args) = (
            Arc::clone(&group),
            op["tool"].as_str().unwrap().to_owned(),
            op["args"].as_object().cloned().unwrap(),
        );
        let action = group
            .handlers()
            .iter()
            .find(|h| h.name == tool)
            .unwrap()
            .permission_action;
        let answer = tokio::task::spawn_blocking(move || call(g.as_ref(), &tool, &args, &ctx))
            .await
            .unwrap();
        let mut a = Map::new();
        a.insert("action".into(), action.into());
        match answer {
            Ok(r) => a.insert("result".into(), r),
            Err(ToolError::NotExecuted(m) | ToolError::Failed(m)) => {
                a.insert("error".into(), m.into())
            }
        };
        answers.push(Value::Object(a));
    }
    host.settle().await;
    answers
}

/// `Documents` takes its host by value; the test keeps a handle to settle it.
struct Shared(Arc<PgDocuments>);

impl octipus_tools::documents::DocumentsHost for Shared {
    async fn list(
        &self,
        ctx: &ToolContext,
        category: Option<&str>,
        limit: Option<f64>,
    ) -> Result<Vec<octipus_tools::documents::Document>, String> {
        self.0.list(ctx, category, limit).await
    }
    async fn find(
        &self,
        ctx: &ToolContext,
        id: &str,
    ) -> Result<Option<octipus_tools::documents::Document>, String> {
        self.0.find(ctx, id).await
    }
    async fn search(
        &self,
        ctx: &ToolContext,
        query: &str,
        limit: f64,
    ) -> Result<Vec<KnowledgeHit>, String> {
        self.0.search(ctx, query, limit).await
    }
    fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64> {
        self.0.read_level(session_id, level)
    }
    async fn read_knowledge(&self, session_id: &str, source_ids: &[Option<String>]) {
        self.0.read_knowledge(session_id, source_ids).await;
    }
    async fn export(
        &self,
        ctx: &ToolContext,
        request: octipus_tools::documents::ExportRequest,
    ) -> Result<octipus_tools::documents::ExportOutcome, String> {
        self.0.export(ctx, request).await
    }
}

fn node(url: &str, root: &Path, protection_on: bool, ops: &[Value]) -> Vec<Value> {
    let repo = common::node_reference();
    let d = tempfile::tempdir().unwrap();
    let (ops_file, searches_file, out_file) = (
        d.path().join("ops.json"),
        d.path().join("searches.json"),
        d.path().join("out.json"),
    );
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    std::fs::write(&searches_file, searches().to_string()).unwrap();
    let out = Command::new(repo.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/documents-db.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&repo)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", d.path().join("home"))
        .env("TMPDIR", "/tmp")
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", d.path().join("ws"))
        .env("DOCUMENTS_PATH", root)
        .env("DATABASE_URL", url)
        .env("STORAGE_MODE", "external")
        .env("DOCS_OPS", &ops_file)
        .env("DOCS_SEARCHES", &searches_file)
        .env("DOCS_OUT", &out_file)
        .env("DOCS_PROTECTION", if protection_on { "on" } else { "off" })
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .expect("the repository's node_modules (vitest) is required");
    assert!(
        out.status.success(),
        "documents db peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(&std::fs::read_to_string(out_file).unwrap()).unwrap()
}

/// Answers and rows with new ids numbered by insertion order, fresh times
/// masked and the storage root replaced; each new row carries its file.
async fn snapshot(db: &PgPool, root: &Path, answers: Vec<Value>) -> Value {
    let docs: Vec<(String, String)> = sqlx::query_as(
        r#"SELECT to_jsonb(d)::text,
                  to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
             FROM documents d ORDER BY created_at, original_name"#,
    )
    .fetch_all(db)
    .await
    .unwrap();
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT id::text || ' ' || coalesce(protection_level::text, '-') FROM sessions ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let root = root.to_string_lossy().into_owned();
    let mut renames: Vec<(String, String)> = Vec::new();
    let mut rows = Vec::new();
    let mut n = 0;
    for (text, created) in docs {
        let mut row: Value = serde_json::from_str(&text).unwrap();
        if row["created_at"].as_str().unwrap() > "2021" {
            n += 1;
            renames.push((created, "<now>".into()));
            let path = row["storage_path"].as_str().unwrap().to_owned();
            row["file"] = std::fs::read_to_string(&path).unwrap().into();
            let stored = row["filename"].as_str().unwrap().to_owned();
            renames.push((row["id"].as_str().unwrap().to_owned(), format!("<new {n}>")));
            renames.push((stored.clone(), format!("<file {n}>")));
            assert!(path.starts_with(&root), "{path} outside {root}");
            row["storage_path"] = path
                .replace(&root, "<root>")
                .replace(&stored, &format!("<file {n}>"))
                .into();
            row["filename"] = format!("<file {n}>").into();
            row["created_at"] = "<now>".into();
            row["processed_at"] = "<now>".into();
        }
        rows.push(row);
    }
    let mut text =
        json!({ "answers": answers, "documents": rows, "sessions": sessions }).to_string();
    for (from, to) in renames {
        text = text.replace(&from, &to);
    }
    serde_json::from_str(&text).unwrap()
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
            .expect("fixtures/documents-db.json (record with RECORD_DOCUMENTS_DB_FIXTURE=1)"),
    )
    .unwrap()
}

async fn rust_side(url: &str, protection_on: bool, ops: &[Value]) -> Value {
    let root = tempfile::tempdir().unwrap();
    let db = PgPool::connect(url).await.unwrap();
    let answers = rust(&db, root.path(), protection_on, ops).await;
    snapshot(&db, root.path(), answers).await
}

/// Facts the recorded result must show, whatever both sides agree on.
fn assert_semantics(doc: &Value) {
    let sessions: Vec<&str> = doc["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        sessions,
        [
            format!("{S1} 4"), // D2 has no level: unclear
            format!("{S2} 4"), // D2 again, within the limit of 2
            format!("{S3} 3"), // read at 2, stored 3 stays
            format!("{S4} 4"), // an uppercase doc id misses the level lookup: unclear
            format!("{S5} 3"), // D1 (2) and D3 (3), then D1 again
            format!("{S6} 4"), // a document gone since indexing
            format!("{S7} 4"), // doc:not-a-uuid counts as unclear
        ]
    );
    let docs = doc["documents"].as_array().unwrap();
    assert_eq!(docs.len(), 9, "three exports saved: {docs:?}");
    let names: Vec<&str> = docs[6..]
        .iter()
        .map(|d| d["original_name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Q3 report.docx", "Export.xlsx", "Ünïcode ✓ x.docx"]);
    assert_eq!(docs[6]["workspace_id"], W1);
    assert!(
        docs[6]["storage_path"]
            .as_str()
            .unwrap()
            .starts_with(&format!("<root>/users/{U1}/workspaces/{W1}/exports/"))
    );
    assert!(
        docs[7]["storage_path"]
            .as_str()
            .unwrap()
            .starts_with(&format!("<root>/users/{U1}/workspaces/default/exports/"))
    );
    assert_eq!(docs[7]["summary"], Value::Null);
    assert_eq!(docs[6]["file"], "docx:Q3: report?:# Q3\n\nDone.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node_rows() {
    let (_pg, url, pool) = start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ops();

    let node_root = tempfile::tempdir().unwrap();
    let node_answers = node(&node_url, node_root.path(), true, &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(&node_db, node_root.path(), node_answers).await;

    let rust_got = rust_side(&rust_url, true, &ops).await;
    assert_eq!(got["answers"].as_array().unwrap().len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        // Known issue #10: Node's query failures carry the SQL; none is sent here.
        assert_eq!(
            rust_got["answers"][i], got["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_eq!(
        rust_got["documents"], got["documents"],
        "the documents rows differ"
    );
    assert_eq!(
        rust_got["sessions"], got["sessions"],
        "the session levels differ"
    );
    assert_semantics(&got);

    if std::env::var_os("RECORD_DOCUMENTS_DB_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&got).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_eq!(recorded(), got, "Node no longer gives the recorded answers");
}

/// With the `protection` module off the level is still raised and stored,
/// but no answer carries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protection_off_hides_levels_but_still_raises_them() {
    let (_pg, url, pool) = start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = vec![
        op(U1, S1, None, "list_documents", json!({ "limit": 1 })),
        op(U1, S2, None, "get_document", json!({ "id": D1 })),
    ];
    let node_root = tempfile::tempdir().unwrap();
    let node_answers = node(&node_url, node_root.path(), false, &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(&node_db, node_root.path(), node_answers).await;
    let rust_got = rust_side(&rust_url, false, &ops).await;
    assert_eq!(rust_got, got);
    assert!(!got.to_string().contains("protectionLevel"), "{got}");
    assert!(
        got["sessions"][1].as_str().unwrap().ends_with(" 2"),
        "{got}"
    );
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_rows() {
    let (_pg, url, pool) = start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let got = rust_side(&rust_url, true, &ops()).await;
    assert_eq!(got, recorded());
    assert_semantics(&got);
}

/// Failures Node answers with Drizzle's `Failed query: <sql>` (known issue
/// #10) answer a plain message in Rust; a space turn is refused, not read in
/// the personal scope (its repository comes with item 4c).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_send_no_sql_and_space_turns_are_refused() {
    let (_pg, url, pool) = start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let answers = rust(
        &db,
        root.path(),
        true,
        &[op(U1, S1, None, "list_documents", json!({ "limit": 2.5 }))],
    )
    .await;
    assert_eq!(answers[0]["error"], "Document query failed.", "{answers:?}");

    let group = Documents::new(host(&db, root.path(), true));
    let ctx = ToolContext {
        user_id: U1.into(),
        session_id: S1.into(),
        in_space: true,
        ..ToolContext::default()
    };
    for (tool, args) in [
        ("list_documents", json!({})),
        ("get_document", json!({ "id": D1 })),
        ("export_document", json!({ "title": "t", "markdown": "x" })),
    ] {
        let args = args.as_object().cloned().unwrap();
        let answer = tokio::task::block_in_place(|| call(&group, tool, &args, &ctx));
        assert!(
            matches!(&answer, Err(ToolError::Failed(m)) if m.contains("Space documents")),
            "{tool}: {answer:?}"
        );
    }
    let saved: i64 = sqlx::query_scalar("SELECT count(*) FROM documents")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(saved, 6, "a refused call wrote a row");
    assert_eq!(
        std::fs::read_dir(root.path()).unwrap().count(),
        0,
        "a refused call wrote a file"
    );
}

/// Falsy limits use the handler default; filename sanitization must preserve
/// exactly 120 UTF-16 units without letting a title choose the storage path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limit_and_export_boundaries_match_live_node_rows() {
    let (_pg, url, pool) = start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let mut ops = Vec::new();
    for limit in [json!(0), Value::Null, json!(false), json!(""), json!(1)] {
        ops.push(op(
            U1,
            "",
            Some(W1),
            "list_documents",
            json!({ "limit": limit }),
        ));
    }
    let long_title = format!("{}😀ignored", "a".repeat(118));
    for title in [long_title.as_str(), "../a\\b:<c>|?*\t\nname", "?*<>"] {
        ops.push(op(
            U1,
            "",
            Some(W1),
            "export_document",
            json!({ "title": title, "markdown": "body ✓", "summary": "" }),
        ));
    }
    let node_root = tempfile::tempdir().unwrap();
    let answers = node(&node_url, node_root.path(), true, &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(&node_db, node_root.path(), answers).await;
    assert_eq!(rust_side(&rust_url, true, &ops).await, got);

    let answers = got["answers"].as_array().unwrap();
    for answer in &answers[1..4] {
        assert_eq!(answer, &answers[0], "falsy limit changed the default");
    }
    assert_ne!(answers[4], answers[0], "limit 1 must constrain the query");
    let rows = got["documents"].as_array().unwrap();
    assert_eq!(rows.len(), 9);
    let names: Vec<_> = rows[6..]
        .iter()
        .map(|r| r["original_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            format!("{}😀.docx", "a".repeat(118)),
            ".. a b c name.docx".into(),
            "export.docx".into()
        ]
    );
    for row in &rows[6..] {
        assert_eq!(row["summary"], "");
        assert!(
            row["storage_path"]
                .as_str()
                .unwrap()
                .starts_with(&format!("<root>/users/{U1}/workspaces/{W1}/exports/"))
        );
    }
}

/// Concurrent write-throughs converge on the highest level, regardless of
/// task scheduling; a second host/session stays independent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_levels_converge_without_touching_other_sessions() {
    let (_pg, url, pool) = start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let host = Arc::new(host(&db, root.path(), true));
    let mut tasks = Vec::new();
    for level in [1, 4, 2, 3, 1, 4, 2] {
        let host = Arc::clone(&host);
        tasks.push(tokio::spawn(async move {
            assert_eq!(host.read_level(S1, Some(level)), Some(level));
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    // Unknown levels are conservatively 4, and invalid/empty sessions must
    // never update a real row. Non-document knowledge sources do nothing.
    assert_eq!(host.read_level("not-a-uuid", Some(0)), Some(4));
    assert_eq!(host.read_level("", Some(5)), Some(4));
    host.read_knowledge(S2, &[None, Some("note:n1".into())])
        .await;
    host.settle().await;
    let levels: Vec<Option<i16>> =
        sqlx::query_scalar("SELECT protection_level FROM sessions ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(levels, [Some(4), None, Some(3), None, None, None, None]);

    let independent = self::host(&db, root.path(), true);
    assert_eq!(independent.read_level(S2, Some(2)), Some(2));
    independent.settle().await;
    // A lower write from another host cannot undo a stored higher level.
    assert_eq!(independent.read_level(S1, Some(2)), Some(2));
    independent.settle().await;
    let levels: Vec<Option<i16>> =
        sqlx::query_scalar("SELECT protection_level FROM sessions ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(levels, [Some(4), Some(2), Some(3), None, None, None, None]);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

/// Eviction may forget a session's in-memory maximum. Its next lower read
/// must preserve the stored maximum and leave unrelated sessions unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_eviction_preserves_persisted_protection() {
    let (_pg, url, pool) = start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let host = host(&db, root.path(), true);

    assert_eq!(host.read_level(S1, Some(4)), Some(4));
    host.settle().await;
    // At the 2,000-session boundary S1 remains cached; the next insertion evicts it.
    // Invalid UUIDs exercise the cache without issuing thousands of SQL writes.
    for i in 0..1_999 {
        assert_eq!(host.read_level(&format!("eviction-{i}"), Some(2)), Some(2));
    }
    assert_eq!(host.read_level(S1, Some(2)), Some(2));
    host.settle().await;
    for i in 1_999..4_000 {
        host.read_level(&format!("eviction-{i}"), Some(2));
    }
    assert_eq!(host.read_level(S1, Some(2)), Some(2));
    host.settle().await;

    let levels: Vec<Option<i16>> =
        sqlx::query_scalar("SELECT protection_level FROM sessions ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(levels, [Some(4), None, Some(3), None, None, None, None]);
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}
