//! `documents` (src/tools/documents/index.ts): the agent lists, reads and
//! searches the uploaded documents of its scope and exports a written
//! deliverable as a Word document or a spreadsheet.
//!
//! The document repository (`reposFor(context).documents`, personal or
//! space), the knowledge search (`getEmbeddingService().hybridSearch` over
//! `agentKnowledgeScope`), the protection level of what was read
//! (`readLevel`, `readKnowledge`) and the export pipeline
//! (`markdownToDocx` / `sheetsToXlsx` and `saveExportedDocument`) are not
//! native yet: they come through [`DocumentsHost`] until the documents
//! subsystem goes native (plan item 4c `1e540ced`). The tool's own rules
//! (filters, fallbacks, answer shapes, argument checks and error texts) are
//! here.

use std::future::Future;
use std::sync::Arc;

use octipus_models::js;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

pub mod pg;
pub use pg::{PgDocuments, RenderError};

const ID: &str = "documents";
const NO_USER: &str = "export_document requires an authenticated user context";
const HINT: &str = "Use get_document with the document ID (from sourceId, format \"doc:<uuid>\") to get full details.";

/// A `documents` row as the repository hands it over (timestamps as ISO text).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub id: String,
    pub original_name: String,
    pub protection_level: Option<i64>,
    pub mime_type: String,
    pub size: i64,
    pub category: Option<String>,
    pub status: String,
    pub summary: Option<String>,
    pub ocr_text: Option<String>,
    pub storage_path: String,
    pub created_at: String,
    pub processed_at: Option<String>,
    pub metadata: Value,
}

/// One `hybridSearch` result (`SearchResult`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeHit {
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub r#abstract: Option<String>,
    pub similarity: f64,
    #[serde(default)]
    pub source_id: Option<String>,
    /// `metadata`, of which the answer carries `filePath`.
    #[serde(default)]
    pub metadata: Value,
}

/// What `export_document` hands the export pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRequest {
    /// `title`, trimmed: the docx title (may be empty).
    pub title: String,
    /// The row's title and the download name's stem (`Export` when `title`
    /// is empty).
    pub save_title: String,
    pub markdown: String,
    /// `docx` or `xlsx`.
    pub format: String,
    /// `summary` when the model passed a string.
    pub summary: Option<String>,
}

/// The export pipeline's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum ExportOutcome {
    /// `SavedExport` (documentId, filename, mimeType, size, downloadUrl).
    Saved(Map<String, Value>),
    /// `DocumentExportError`: answered as `{ error }`.
    Refused(String),
}

/// What the tool needs from the rest of the install. Every `Err` is the
/// message of what Node's counterpart throws.
pub trait DocumentsHost: Send + Sync + 'static {
    /// `listOwn(limit)`, or `listOwnByCategory(category, limit)` with a
    /// category, in the context's scope. `None`: no `LIMIT` (see
    /// [`repo_limit`]).
    fn list(
        &self,
        ctx: &ToolContext,
        category: Option<&str>,
        limit: Option<f64>,
    ) -> impl Future<Output = Result<Vec<Document>, String>> + Send;
    /// `findById(id)` in the context's scope.
    fn find(
        &self,
        ctx: &ToolContext,
        id: &str,
    ) -> impl Future<Output = Result<Option<Document>, String>> + Send;
    /// `hybridSearch(agentKnowledgeScope(ctx), query, limit, 'document')`.
    fn search(
        &self,
        ctx: &ToolContext,
        query: &str,
        limit: f64,
    ) -> impl Future<Output = Result<Vec<KnowledgeHit>, String>> + Send;
    /// `readLevel(context, level)`: raises the session's level, returns the
    /// level the agent sees (`None`: the key is left out).
    fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64>;
    /// `readKnowledge(sessionId, hits)`; never fails (unreadable levels
    /// count as unclear in Node).
    fn read_knowledge(
        &self,
        session_id: &str,
        source_ids: &[Option<String>],
    ) -> impl Future<Output = ()> + Send;
    /// Render (`markdownToDocx` / `markdownToSheets` + `sheetsToXlsx`) and
    /// `saveExportedDocument` (in a space: after `repos.can('write')`).
    fn export(
        &self,
        ctx: &ToolContext,
        request: ExportRequest,
    ) -> impl Future<Output = Result<ExportOutcome, String>> + Send;
}

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "Read and list documents",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "search",
        description: "Search documents via knowledge base",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "export",
        description: "Write a document to the user's files as .docx or .xlsx",
        default_level: Level::Allow,
        dangerous: false,
    },
];

fn handlers() -> Vec<Handler> {
    let mut export = Handler {
        name: "export_document",
        description: "Turn a finished piece of writing into a file the user can open and send on. Give it the whole deliverable as markdown. format=\"docx\" writes a Word document (headings, bold/italic, bullet and numbered lists, quotes, code blocks and tables all carry over); format=\"xlsx\" writes a spreadsheet with one sheet per markdown table, named after the heading above each table. Returns a download URL. Use this when the user asks for a document, a report, a deck of numbers or \"send me a file\" — not for saving working notes, which belong in notes or filesystem.",
        parameters: parameter_schema(&[
            (
                "title",
                "string",
                "Document title — also the download filename",
                true,
                None,
            ),
            (
                "markdown",
                "string",
                "The whole document as markdown",
                true,
                None,
            ),
            (
                "format",
                "string",
                "docx (default) or xlsx",
                false,
                Some("docx".into()),
            ),
            (
                "summary",
                "string",
                "One-line summary shown in the documents list",
                false,
                None,
            ),
        ]),
        permission_action: "export",
    };
    export.parameters["properties"]["format"]["enum"] = json!(["docx", "xlsx"]);
    vec![
        Handler {
            name: "list_documents",
            description: "List uploaded documents with optional category and status filters.",
            parameters: parameter_schema(&[
                (
                    "category",
                    "string",
                    "Filter by category (invoices, contracts, reports, correspondence, technical, receipts, legal, medical, financial, other)",
                    false,
                    None,
                ),
                (
                    "status",
                    "string",
                    "Filter by status (queued, processing, completed, failed)",
                    false,
                    None,
                ),
                (
                    "limit",
                    "number",
                    "Max results (default: 20)",
                    false,
                    Some(20.into()),
                ),
            ]),
            permission_action: "read",
        },
        Handler {
            name: "get_document",
            description: "Get full document details including OCR text and summary by document ID.",
            parameters: parameter_schema(&[("id", "string", "The document ID", true, None)]),
            permission_action: "read",
        },
        Handler {
            name: "search_documents",
            description: "Search uploaded documents using hybrid search (semantic + keyword) over their indexed content.",
            parameters: parameter_schema(&[
                ("query", "string", "The search query", true, None),
                (
                    "limit",
                    "number",
                    "Max results (default: 5)",
                    false,
                    Some(5.into()),
                ),
            ]),
            permission_action: "search",
        },
        export,
    ]
}

/// `untrustedSource`: the result reaches the model inside the untrusted
/// envelope with this source.
#[must_use]
pub fn untrusted_source(name: &str) -> Option<&'static str> {
    match name {
        "get_document" => Some("documents:get_document"),
        "search_documents" => Some("documents:search_documents"),
        _ => None,
    }
}

/// `requires`: the capabilities a handler is offered only with.
#[must_use]
pub fn requires(name: &str) -> &'static [&'static str] {
    if name == "search_documents" {
        &["embedding"]
    } else {
        &[]
    }
}

/// The `documents` group over a [`DocumentsHost`].
pub struct Documents<H> {
    host: Arc<H>,
    handlers: Vec<Handler>,
}

impl<H: DocumentsHost> Documents<H> {
    #[must_use]
    pub fn new(host: H) -> Self {
        Self {
            host: Arc::new(host),
            handlers: handlers(),
        }
    }

    /// `protectionLevel: readLevel(context, level)`; `undefined` drops the key.
    fn level(&self, v: &mut Value, ctx: &ToolContext, level: Option<i64>) {
        if let Some(l) = self.host.read_level(&ctx.session_id, level) {
            v["protectionLevel"] = l.into();
        }
    }

    #[allow(clippy::too_many_lines)] // one arm per handler
    async fn exec(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let fail = ToolError::Failed;
        match name {
            "list_documents" => {
                let limit = repo_limit(args.get("limit"), 20.0);
                let category = truthy(args.get("category")).then(|| js_string(&args["category"]));
                let mut docs = self
                    .host
                    .list(ctx, category.as_deref(), limit)
                    .await
                    .map_err(fail)?;
                if truthy(args.get("status")) {
                    let status = js_string(&args["status"]);
                    docs.retain(|d| d.status == status);
                }
                if docs.is_empty() {
                    return Ok(json!({ "documents": [], "message": "No documents found." }));
                }
                let documents: Vec<Value> = docs
                    .iter()
                    .map(|d| {
                        let mut v = json!({
                            "id": d.id, "originalName": d.original_name, "mimeType": d.mime_type,
                            "size": d.size, "category": d.category, "status": d.status,
                            "summary": d.summary, "createdAt": d.created_at,
                        });
                        self.level(&mut v, ctx, d.protection_level);
                        v
                    })
                    .collect();
                Ok(json!({ "documents": documents }))
            }
            "get_document" => {
                let id = js_string(&args["id"]);
                let Some(d) = self.host.find(ctx, &id).await.map_err(fail)? else {
                    return Ok(json!({ "error": "Document not found." }));
                };
                let mut v = json!({
                    "id": d.id, "originalName": d.original_name, "mimeType": d.mime_type,
                    "size": d.size, "category": d.category, "status": d.status,
                    "ocrText": d.ocr_text, "summary": d.summary, "storagePath": d.storage_path,
                    "createdAt": d.created_at, "processedAt": d.processed_at, "metadata": d.metadata,
                });
                self.level(&mut v, ctx, d.protection_level);
                Ok(v)
            }
            "search_documents" => {
                let limit = number_or(args.get("limit"), 5.0);
                let query = js_string(&args["query"]);
                let results = self.host.search(ctx, &query, limit).await.map_err(fail)?;
                if results.is_empty() {
                    return Ok(json!({ "results": [], "message": "No matching documents found." }));
                }
                // Document chunks (`doc:<id>`) first; any document-type hit otherwise.
                let doc_hits: Vec<&KnowledgeHit> = results
                    .iter()
                    .filter(|r| {
                        r.source_id
                            .as_deref()
                            .is_some_and(|s| s.starts_with("doc:"))
                    })
                    .collect();
                let hits = if doc_hits.is_empty() {
                    results.iter().collect()
                } else {
                    doc_hits
                };
                let source_ids: Vec<Option<String>> =
                    hits.iter().map(|h| h.source_id.clone()).collect();
                self.host.read_knowledge(&ctx.session_id, &source_ids).await;
                let results: Vec<Value> = hits.into_iter().map(hit_answer).collect();
                Ok(json!({ "results": results, "hint": HINT }))
            }
            "export_document" => {
                if ctx.user_id.is_empty() {
                    return Err(fail(NO_USER.into()));
                }
                let text = |k: &str| args.get(k).filter(|v| !v.is_null()).map(js_string);
                let title = js::trim(&text("title").unwrap_or_default()).to_owned();
                let markdown = text("markdown").unwrap_or_default();
                let format = text("format").map_or_else(|| "docx".into(), |f| f.to_lowercase());
                if format != "docx" && format != "xlsx" {
                    return Ok(
                        json!({ "error": format!("Unknown format \"{format}\" — use docx or xlsx") }),
                    );
                }
                if js::trim(&markdown).is_empty() {
                    return Ok(json!({ "error": "markdown is empty — pass the document body" }));
                }
                let request = ExportRequest {
                    save_title: if title.is_empty() {
                        "Export".into()
                    } else {
                        title.clone()
                    },
                    title,
                    markdown,
                    format: format.clone(),
                    summary: args
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                };
                match self.host.export(ctx, request).await.map_err(fail)? {
                    ExportOutcome::Refused(message) => Ok(json!({ "error": message })),
                    ExportOutcome::Saved(mut saved) => {
                        saved.insert("format".into(), format.into());
                        Ok(Value::Object(saved))
                    }
                }
            }
            _ => Err(fail(format!("Unknown handler {name}"))),
        }
    }
}

impl<H: DocumentsHost> ToolGroup for Documents<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.exec(name, args, ctx))
    }
}

fn hit_answer(r: &KnowledgeHit) -> Value {
    let summary = match r.r#abstract.as_deref() {
        Some(a) if !a.is_empty() => a.to_owned(),
        // `r.content.slice(0, 200)` in UTF-16 units. A cut inside a surrogate
        // pair leaves Node a lone surrogate, which the pg driver stores as
        // U+FFFD; U+FFFD stands in for it here (same length, same stored text).
        _ => {
            let units: Vec<u16> = r.content.encode_utf16().take(200).collect();
            String::from_utf16_lossy(&units)
        }
    };
    let mut v = json!({
        "id": r.id,
        "abstract": summary,
        "similarity": to_fixed3(r.similarity),
        "sourceId": r.source_id,
    });
    // `r.metadata.filePath`: `undefined` drops the key, `null` stays.
    if let Some(path) = r.metadata.get("filePath") {
        v["filePath"] = path.clone();
    }
    v
}

/// `(args.limit as number) || fallback` as the repository's Drizzle
/// `.limit()` takes it: a number from 0 up is the `LIMIT`; a negative number
/// or a truthy non-number (`"3"`, `true`) sets none, so every row comes back.
// ponytail: an object or array limit sets none here; Node binds it and its query fails.
fn repo_limit(v: Option<&Value>, fallback: f64) -> Option<f64> {
    if !truthy(v) {
        return Some(fallback);
    }
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|n| *n >= 0.0),
        _ => None,
    }
}

/// `(args.x as number) || fallback`: a falsy value takes the fallback.
// ponytail: a numeric string counts as its number (Drizzle's `.limit("5")`); other truthy non-numbers take the fallback.
fn number_or(v: Option<&Value>, fallback: f64) -> f64 {
    if !truthy(v) {
        return fallback;
    }
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(fallback),
        Some(Value::String(s)) => js::string_to_number(s).unwrap_or(fallback),
        _ => fallback,
    }
}

/// JavaScript's `String(v)` for the argument types a model sends.
// ponytail: objects/arrays stringify as JSON, not "[object Object]"; add when a caller sends them.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => js::stringify(other),
    }
}

/// `n.toFixed(3)`. Rust's `{:.3}` rounds an exact tie to even; JavaScript
/// picks the larger magnitude. Exact binary ties at the third decimal are
/// odd multiples of 1/16.
#[allow(clippy::float_cmp)] // exact ties are the point
fn to_fixed3(n: f64) -> String {
    let sixteenths = n * 16.0;
    if sixteenths.fract() == 0.0 && sixteenths.rem_euclid(2.0) == 1.0 {
        return format!("{:.3}", n + 0.0001_f64.copysign(n));
    }
    format!("{n:.3}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed3_rounds_ties_away_from_zero() {
        assert_eq!(to_fixed3(0.0625), "0.063");
        assert_eq!(to_fixed3(0.1875), "0.188");
        assert_eq!(to_fixed3(-0.0625), "-0.063");
        assert_eq!(to_fixed3(0.125), "0.125");
        assert_eq!(to_fixed3(0.016_393_442), "0.016");
        assert_eq!(to_fixed3(1.0), "1.000");
    }

    #[test]
    fn repo_limit_follows_drizzle() {
        assert_eq!(repo_limit(None, 20.0), Some(20.0));
        assert_eq!(repo_limit(Some(&json!(0)), 20.0), Some(20.0));
        assert_eq!(repo_limit(Some(&json!("")), 20.0), Some(20.0));
        assert_eq!(repo_limit(Some(&json!(3)), 20.0), Some(3.0));
        assert_eq!(repo_limit(Some(&json!(-1)), 20.0), None);
        assert_eq!(repo_limit(Some(&json!("3")), 20.0), None);
        assert_eq!(repo_limit(Some(&json!(true)), 20.0), None);
    }

    #[test]
    fn number_or_follows_javascript_truthiness() {
        assert!((number_or(None, 20.0) - 20.0).abs() < f64::EPSILON);
        assert!((number_or(Some(&json!(0)), 20.0) - 20.0).abs() < f64::EPSILON);
        assert!((number_or(Some(&json!(3)), 20.0) - 3.0).abs() < f64::EPSILON);
        assert!((number_or(Some(&json!("7")), 20.0) - 7.0).abs() < f64::EPSILON);
    }
}
