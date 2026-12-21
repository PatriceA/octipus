//! Documents parity: the same calls run through Node's `DocumentsTool`
//! handlers (tests/documents-peer.test.ts, under vitest) and through
//! `octipus_tools::Documents`. Answers (results, errors, the manifest with
//! its untrusted sources and requirements, and afterwards the protection
//! levels read, the knowledge hits handed over and the exported rows) must
//! be equal. `fixtures/documents.json` is Node's side, recorded with
//! `RECORD_DOCUMENTS_FIXTURE=1`; it keeps the check alive once src/ is gone.
//! The live comparison needs the repository's `node_modules`.
//!
//! The repository, the knowledge search, `readLevel` / `readKnowledge` and
//! the export pipeline are not native: both sides get the same in-memory
//! stand-in (see the peer's header).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use octipus_models::js;
use octipus_tools::documents::{
    self, Document, DocumentsHost, ExportOutcome, ExportRequest, KnowledgeHit,
};
use octipus_tools::permissions::Level;
use octipus_tools::{Documents, ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};

const U1: &str = "00000000-0000-4000-8000-0000000000a1";
const U2: &str = "00000000-0000-4000-8000-0000000000a2";
/// A signed-in user whose search backend fails.
const U_SEARCH_DOWN: &str = "00000000-0000-4000-8000-0000000000ff";
const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/documents.json")
}

fn doc_id(n: u8) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn doc(n: u8, user: &str, category: Option<&str>, status: &str, level: Value, day: u8) -> Value {
    json!({
        "id": doc_id(n), "userId": user, "originalName": format!("file-{n}.pdf"),
        "protectionLevel": level, "mimeType": "application/pdf", "size": 1000 + u32::from(n),
        "category": category, "status": status,
        "summary": if n.is_multiple_of(2) { Value::Null } else { format!("Summary {n}").into() },
        "ocrText": format!("OCR text of {n}"), "storagePath": format!("/docs/{n}.pdf"),
        "createdAt": format!("2026-11-{day:02}T10:00:00.000Z"),
        "processedAt": if status == "completed" { format!("2026-11-{day:02}T10:05:00.000Z").into() } else { Value::Null },
        "metadata": { "pages": n },
    })
}

fn seed() -> Value {
    let hit = |id: &str, source: Value, abs: Value, content: &str, sim: f64, meta: Value| json!({ "id": id, "sourceId": source, "abstract": abs, "content": content, "similarity": sim, "metadata": meta });
    let long = "Ä".repeat(150) + &"😀".repeat(60);
    // 1 + 2·99 units, then the 200th unit is a high surrogate.
    let split = "a".to_owned() + &"😀".repeat(150);
    json!({
        "documents": [
            doc(1, U1, Some("invoices"), "completed", json!(2), 1),
            doc(2, U1, Some("contracts"), "failed", Value::Null, 3),
            doc(3, U1, Some("invoices"), "queued", json!(4), 2),
            doc(4, U1, None, "completed", json!(1), 5),
            doc(5, U2, Some("invoices"), "completed", json!(3), 4),
        ],
        "searches": {
            "invoice": [
                hit("k1", format!("doc:{}", doc_id(1)).into(), "An invoice".into(), "c1", 0.0625, json!({ "filePath": "/docs/1.pdf" })),
                hit("k2", "note:abc".into(), Value::Null, "note content", 0.5, json!({})),
                hit("k3", format!("doc:{}", doc_id(3)).into(), "".into(), &long, 0.016_393_442, json!({ "filePath": null })),
            ],
            "split": [hit("k6", Value::Null, Value::Null, &split, 0.25, json!({}))],
            "notes only": [
                hit("k4", "note:x".into(), "First".into(), "x", 0.1875, json!({})),
                hit("k5", Value::Null, Value::Null, "plain", 0.333_333_33, json!({ "filePath": "/n" })),
            ],
        },
    })
}

fn op(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn as_user(mut v: Value, user: &str) -> Value {
    v["user"] = user.into();
    v
}

fn ops() -> Vec<Value> {
    vec![
        op("#manifest", json!({})),
        op("list_documents", json!({})),
        op("list_documents", json!({ "limit": 2 })),
        op("list_documents", json!({ "limit": "3" })),
        op("list_documents", json!({ "limit": 0 })),
        op("list_documents", json!({ "category": "invoices" })),
        op("list_documents", json!({ "category": "" })),
        op("list_documents", json!({ "status": "completed" })),
        op(
            "list_documents",
            json!({ "category": "invoices", "status": "failed" }),
        ),
        op("list_documents", json!({ "category": "nothing" })),
        as_user(op("list_documents", json!({})), U2),
        as_user(op("list_documents", json!({})), "u-throw"),
        op("get_document", json!({ "id": doc_id(1) })),
        op("get_document", json!({ "id": doc_id(2) })),
        op("get_document", json!({ "id": doc_id(5) })),
        op("get_document", json!({ "id": "not-a-uuid" })),
        op("get_document", json!({})),
        as_user(op("get_document", json!({ "id": doc_id(1) })), "u-throw"),
        op("search_documents", json!({ "query": "invoice" })),
        op(
            "search_documents",
            json!({ "query": "invoice", "limit": 2 }),
        ),
        op("search_documents", json!({ "query": "notes only" })),
        op("search_documents", json!({ "query": "split" })),
        op("search_documents", json!({ "query": "nothing" })),
        op("search_documents", json!({})),
        as_user(op("search_documents", json!({ "query": "invoice" })), ""),
        as_user(
            op("search_documents", json!({ "query": "invoice" })),
            "u-throw",
        ),
        as_user(
            op("search_documents", json!({ "query": "invoice" })),
            U_SEARCH_DOWN,
        ),
        op(
            "export_document",
            json!({ "title": "  Q3 Report ", "markdown": "# Q3\n\nText" }),
        ),
        op(
            "export_document",
            json!({ "title": "Numbers", "markdown": "| a |\n|---|\n| 1 |", "format": "XLSX", "summary": "Sheet" }),
        ),
        op(
            "export_document",
            json!({ "title": "   ", "markdown": "body", "summary": 7 }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": "body", "format": "pdf" }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": " \n\t " }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": "  ", "format": "pdf" }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": "x #refuse", "format": "xlsx" }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": "x #crash" }),
        ),
        op(
            "export_document",
            json!({ "title": 42, "markdown": "body", "format": null }),
        ),
        op("export_document", json!({ "title": "T" })),
        as_user(
            op(
                "export_document",
                json!({ "title": "T", "markdown": "body" }),
            ),
            "",
        ),
        as_user(
            op(
                "export_document",
                json!({ "title": "T", "markdown": "body" }),
            ),
            "u-throw",
        ),
        op("#state", json!({})),
    ]
}

// ── The in-memory stand-in, the same as the peer's ─────────────────

#[derive(Default)]
struct Store {
    levels: Vec<Value>,
    knowledge: Vec<Value>,
    exports: Vec<Value>,
    counter: u32,
}

struct FakeHost {
    seed: Value,
    store: Mutex<Store>,
}

fn guard(ctx: &ToolContext) -> Result<(), String> {
    if ctx.user_id == "u-throw" {
        return Err("database unavailable".into());
    }
    Ok(())
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

impl FakeHost {
    fn docs(&self, ctx: &ToolContext) -> Vec<Value> {
        self.seed["documents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["userId"] == ctx.user_id.as_str())
            .cloned()
            .collect()
    }

    fn state(&self) -> Value {
        let s = self.store.lock().unwrap();
        json!({ "levels": s.levels, "knowledge": s.knowledge, "exports": s.exports })
    }
}

fn to_doc(v: Value) -> Document {
    serde_json::from_value(v).unwrap()
}

/// Rust's side reads the shared store through this wrapper.
struct Shared(Arc<FakeHost>);

impl DocumentsHost for Shared {
    async fn list(
        &self,
        ctx: &ToolContext,
        category: Option<&str>,
        limit: Option<f64>,
    ) -> Result<Vec<Document>, String> {
        guard(ctx)?;
        let mut docs: Vec<Value> = self
            .0
            .docs(ctx)
            .into_iter()
            .filter(|d| category.is_none_or(|c| d["category"] == c))
            .collect();
        docs.sort_by(|a, b| {
            b["createdAt"]
                .as_str()
                .cmp(&a["createdAt"].as_str())
                .then_with(|| b["id"].as_str().cmp(&a["id"].as_str()))
        });
        if let Some(limit) = limit {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let n = limit as usize;
            docs.truncate(n);
        }
        Ok(docs.into_iter().map(to_doc).collect())
    }

    async fn find(&self, ctx: &ToolContext, id: &str) -> Result<Option<Document>, String> {
        guard(ctx)?;
        if !is_uuid(id) {
            return Ok(None);
        }
        Ok(self
            .0
            .docs(ctx)
            .into_iter()
            .find(|d| d["id"] == id)
            .map(to_doc))
    }

    async fn search(
        &self,
        ctx: &ToolContext,
        query: &str,
        limit: f64,
    ) -> Result<Vec<KnowledgeHit>, String> {
        // `agentKnowledgeScope`'s `requireUserId`.
        if ctx.user_id.is_empty() || !is_uuid(&ctx.user_id) {
            let got = if ctx.user_id.is_empty() {
                "no user id".to_owned()
            } else {
                format!("\"{}\"", ctx.user_id)
            };
            return Err(format!(
                "Knowledge access needs a signed-in user (got {got}); the knowledge base is per user"
            ));
        }
        if ctx.user_id == U_SEARCH_DOWN {
            return Err("search backend down".into());
        }
        let hits = self.0.seed["searches"][query]
            .as_array()
            .cloned()
            .unwrap_or_default();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let hits: Vec<Value> = hits.into_iter().take(limit.max(0.0) as usize).collect();
        Ok(hits
            .into_iter()
            .map(|h| serde_json::from_value(h).unwrap())
            .collect())
    }

    fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64> {
        self.0
            .store
            .lock()
            .unwrap()
            .levels
            .push(json!([session_id, level]));
        Some(level.filter(|l| (1..=4).contains(l)).unwrap_or(4))
    }

    async fn read_knowledge(&self, session_id: &str, source_ids: &[Option<String>]) {
        self.0
            .store
            .lock()
            .unwrap()
            .knowledge
            .push(json!([session_id, source_ids]));
    }

    async fn export(&self, ctx: &ToolContext, r: ExportRequest) -> Result<ExportOutcome, String> {
        if r.markdown.contains("#refuse") {
            return Ok(ExportOutcome::Refused(
                "Nothing to export — no tables in the markdown".into(),
            ));
        }
        if r.markdown.contains("#crash") {
            return Err("renderer crashed".into());
        }
        let (content, mime) = if r.format == "docx" {
            (format!("docx:{}:{}", r.title, r.markdown), DOCX)
        } else {
            (format!("xlsx:{}", r.markdown), XLSX)
        };
        if ctx.user_id == "u-throw" {
            return Err("database unavailable".into());
        }
        let mut s = self.0.store.lock().unwrap();
        s.counter += 1;
        let id = format!("00000000-0000-4000-9000-{:012}", s.counter);
        s.exports.push(json!({
            "id": id, "userId": ctx.user_id, "workspaceId": ctx.workspace_id,
            "title": r.save_title, "extension": r.format, "mimeType": mime, "content": content,
            "summary": r.summary, "space": false,
        }));
        let saved = json!({
            "documentId": id, "filename": format!("{}.{}", r.save_title, r.format), "mimeType": mime,
            "size": content.len(), "downloadUrl": format!("/api/documents/{id}/raw?download=1"),
        });
        Ok(ExportOutcome::Saved(saved.as_object().unwrap().clone()))
    }
}

fn manifest(group: &Documents<Shared>) -> Value {
    let permissions: Vec<Value> = group
        .permissions()
        .iter()
        .map(|p| {
            let level = match p.default_level {
                Level::Allow => "ALLOW",
                Level::Ask => "ASK",
                Level::Deny => "DENY",
            };
            json!({ "action": p.action, "description": p.description, "defaultLevel": level })
        })
        .collect();
    let handlers: Vec<Value> = group
        .handlers()
        .iter()
        .map(|h| {
            json!({
                "name": h.name, "description": h.description, "parameters": h.parameters,
                "action": h.permission_action,
                "untrustedSource": documents::untrusted_source(h.name),
                "requires": documents::requires(h.name),
            })
        })
        .collect();
    json!({ "permissions": permissions, "handlers": handlers })
}

fn answer(group: &Documents<Shared>, host: &FakeHost, op: &Value) -> Value {
    let tool = op["tool"].as_str().unwrap();
    if tool == "#manifest" {
        return manifest(group);
    }
    if tool == "#state" {
        return host.state();
    }
    let args = op["args"].as_object().cloned().unwrap();
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: op["user"].as_str().unwrap_or(U1).into(),
        session_id: op["session"].as_str().unwrap_or("s1").into(),
        role: "general".into(),
        ..ToolContext::default()
    };
    let mut a = Map::new();
    if let Some(h) = group.handlers().iter().find(|h| h.name == tool) {
        a.insert("action".into(), h.permission_action.into());
    }
    match call(group, tool, &args, &ctx) {
        Ok(r) => a.insert("result".into(), r),
        Err(ToolError::NotExecuted(m)) => a.insert("notExecuted".into(), m.into()),
        Err(ToolError::Failed(m)) => a.insert("error".into(), m.into()),
    };
    Value::Object(a)
}

fn rust(ops: &[Value]) -> Value {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let host = Arc::new(FakeHost {
        seed: seed(),
        store: Mutex::new(Store::default()),
    });
    let group = Documents::new(Shared(Arc::clone(&host)));
    let answers: Vec<Value> = ops.iter().map(|op| answer(&group, &host, op)).collect();
    js::normalize(Value::Array(answers))
}

fn node(d: &Path, ops: &[Value]) -> Value {
    let root = node_reference();
    let ops_file = d.join("ops.json");
    let seed_file = d.join("seed.json");
    let out_file = d.join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    std::fs::write(&seed_file, seed().to_string()).unwrap();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/documents.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", d.join("home"))
        .env("TMPDIR", "/tmp")
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", d.join("ws"))
        .env("DOCS_OPS", &ops_file)
        .env("DOCS_SEED", &seed_file)
        .env("DOCS_OUT", &out_file)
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
        "documents peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    js::normalize(answers)
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/documents.json (record with RECORD_DOCUMENTS_FIXTURE=1)"),
    )
    .unwrap()
}

/// Node and Rust give equal answers and stand-in states; Node's side is
/// still the fixture.
#[test]
fn rust_matches_node() {
    let ops = ops();
    let rust_side = rust(&ops);
    let want = if node_reference().join("node_modules/.bin/vitest").exists()
        && node_reference()
            .join("src/tools/documents/index.ts")
            .exists()
    {
        let d = tempfile::tempdir().unwrap();
        let live = node(d.path(), &ops);
        if std::env::var_os("RECORD_DOCUMENTS_FIXTURE").is_some() {
            std::fs::write(
                fixture(),
                serde_json::to_string_pretty(&live).unwrap() + "\n",
            )
            .unwrap();
        }
        assert_eq!(live, recorded(), "the recorded fixture is stale");
        live
    } else {
        recorded()
    };
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(rust_side[i], want[i], "op {i} differs from Node: {op}");
    }
    assert_eq!(
        rust_side.as_array().unwrap().len(),
        want.as_array().unwrap().len()
    );
}

/// A 200-unit abstract cut through a surrogate pair keeps 200 units, the
/// lone half as U+FFFD (Node's slice; the stored text).
#[test]
fn abstract_cut_inside_surrogate_pair_keeps_200_units() {
    let answers = rust(&[op("search_documents", json!({ "query": "split" }))]);
    let summary = answers[0]["result"]["results"][0]["abstract"]
        .as_str()
        .unwrap();
    assert_eq!(summary.encode_utf16().count(), 200);
    assert_eq!(summary, "a".to_owned() + &"😀".repeat(99) + "\u{fffd}");
}

#[test]
fn status_filter_and_search_preference_apply_after_host_limit() {
    let answers = rust(&[
        op("list_documents", json!({ "limit": 1, "status": "failed" })),
        op(
            "search_documents",
            json!({ "query": "invoice", "limit": 2 }),
        ),
        op("#state", json!({})),
    ]);
    assert_eq!(
        answers[0]["result"],
        json!({
            "documents": [], "message": "No documents found."
        })
    );
    assert_eq!(answers[1]["result"]["results"].as_array().unwrap().len(), 1);
    assert_eq!(answers[1]["result"]["results"][0]["id"], "k1");
    assert_eq!(
        answers[2]["knowledge"],
        json!([["s1", [format!("doc:{}", doc_id(1))]]])
    );
    assert_eq!(answers[2]["levels"], json!([]));
}

#[test]
fn missing_foreign_and_failed_reads_do_not_record_access() {
    let answers = rust(&[
        op("get_document", json!({ "id": doc_id(5) })),
        op("get_document", json!({ "id": "missing" })),
        op("search_documents", json!({ "query": "nothing" })),
        as_user(op("get_document", json!({ "id": doc_id(1) })), "u-throw"),
        as_user(
            op("search_documents", json!({ "query": "invoice" })),
            U_SEARCH_DOWN,
        ),
        op("#state", json!({})),
    ]);
    for i in [0, 1] {
        assert_eq!(
            answers[i]["result"],
            json!({ "error": "Document not found." })
        );
    }
    assert_eq!(
        answers[2]["result"],
        json!({
            "results": [], "message": "No matching documents found."
        })
    );
    assert_eq!(answers[3]["error"], "database unavailable");
    assert_eq!(answers[4]["error"], "search backend down");
    assert_eq!(
        answers[5],
        json!({ "levels": [], "knowledge": [], "exports": [] })
    );
}

#[test]
fn rejected_exports_leave_store_empty() {
    let answers = rust(&[
        op(
            "export_document",
            json!({ "title": "T", "markdown": "body", "format": "pdf" }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": "\u{feff}\u{a0}\n\t" }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": "#refuse", "format": "xlsx" }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": "#crash" }),
        ),
        as_user(
            op(
                "export_document",
                json!({ "title": "T", "markdown": "body" }),
            ),
            "",
        ),
        op("#state", json!({})),
    ]);
    assert_eq!(
        answers[0]["result"]["error"],
        "Unknown format \"pdf\" — use docx or xlsx"
    );
    assert_eq!(
        answers[1]["result"]["error"],
        "markdown is empty — pass the document body"
    );
    assert_eq!(
        answers[2]["result"]["error"],
        "Nothing to export — no tables in the markdown"
    );
    assert_eq!(answers[3]["error"], "renderer crashed");
    assert_eq!(
        answers[4]["error"],
        "export_document requires an authenticated user context"
    );
    assert_eq!(
        answers[5],
        json!({ "levels": [], "knowledge": [], "exports": [] })
    );
}

#[test]
fn exports_normalize_title_and_format_but_preserve_body() {
    let answers = rust(&[
        op(
            "export_document",
            json!({
                "title": "\u{feff}\u{a0}Report\u{a0}", "format": "DoCx",
                "markdown": "  😀 body\n", "summary": ""
            }),
        ),
        op(
            "export_document",
            json!({ "title": "   ", "markdown": "body", "summary": 7 }),
        ),
        op("#state", json!({})),
    ]);
    assert_eq!(answers[0]["result"]["format"], "docx");
    assert_eq!(answers[0]["result"]["filename"], "Report.docx");
    assert_eq!(answers[1]["result"]["filename"], "Export.docx");
    assert_eq!(
        answers[2]["exports"][0]["content"],
        "docx:Report:  😀 body\n"
    );
    assert_eq!(answers[2]["exports"][0]["summary"], "");
    assert_eq!(answers[2]["exports"][1]["summary"], Value::Null);
    assert_eq!(answers[2]["exports"].as_array().unwrap().len(), 2);
}

#[test]
fn additional_boundaries_match_live_node() {
    let ops = vec![
        op("list_documents", json!({ "limit": 1, "status": "failed" })),
        op("list_documents", json!({ "limit": null, "category": null })),
        op("list_documents", json!({ "limit": "0" })),
        op(
            "search_documents",
            json!({ "query": "invoice", "limit": 0 }),
        ),
        op(
            "search_documents",
            json!({ "query": "invoice", "limit": "2" }),
        ),
        op(
            "export_document",
            json!({ "title": "\u{feff}\u{a0}Report\u{a0}", "markdown": "  😀 body\n", "format": "DoCx", "summary": "" }),
        ),
        op(
            "export_document",
            json!({ "title": "T", "markdown": "\u{feff}\u{a0}\n\t" }),
        ),
        op("#state", json!({})),
    ];
    let d = tempfile::tempdir().unwrap();
    assert_eq!(rust(&ops), node(d.path(), &ops));
}

/// Informational throughput sample; correctness never depends on wall time.
#[test]
fn list_throughput_sample_keeps_reads_isolated() {
    let mut ops = vec![op("list_documents", json!({ "limit": 1 })); 1_000];
    ops.push(op("#state", json!({})));
    let start = std::time::Instant::now();
    let answers = rust(&ops);
    println!("1000 list_documents calls: {:?}", start.elapsed());
    for answer in answers.as_array().unwrap().iter().take(1_000) {
        assert_eq!(answer["result"]["documents"].as_array().unwrap().len(), 1);
        assert_eq!(answer["result"]["documents"][0]["id"], doc_id(4));
    }
    assert_eq!(answers[1_000]["levels"].as_array().unwrap().len(), 1_000);
    assert_eq!(answers[1_000]["exports"], json!([]));
    assert_eq!(
        rust(&[op("#state", json!({}))])[0],
        json!({
            "levels": [], "knowledge": [], "exports": []
        })
    );
}
