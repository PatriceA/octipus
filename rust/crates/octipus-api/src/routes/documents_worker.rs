//! The document worker: `DocumentQueue`'s drain (src/core/documents/queue.ts)
//! over `background_jobs` rows of kind `document`, and `DocumentProcessor`
//! (src/core/documents/processor.ts): text extraction (plain text, Office
//! formats, PDF), OCR / vision for images and scanned PDFs, categorising,
//! summarising, knowledge indexing, filing into the category folder, and
//! closing the job row.
//!
//! Deviations, each failing closed:
//! - PDF text comes from poppler's `pdftotext -layout` (Node's fallback);
//!   pdfjs' table reconstruction (pdf-layout.ts) is not ported, and no PDF
//!   crate passes `cargo deny` today (lopdf RUSTSEC-2026-0187 /
//!   ttf-parser RUSTSEC-2026-0192).
//! - Legacy `.doc` is read natively ([`legacy_doc`], word-extractor's
//!   algorithm); `.ppt` is refused as in Node.
//! - docx/pptx parts are read with bounded expansion ([`ZIP_ENTRY_MAX`],
//!   [`ZIP_TOTAL_MAX`]): a zip bomb fails the document instead of the process.
//! - `docx` becomes plain paragraphs with `#` headings and `-` list items
//!   rather than mammoth's full markdown.
//! - A protected document (level ≥ 2, protection module on) is categorised
//!   and summarised only by models that run locally. With none, one at level
//!   3-4 fails with the reason and one at level 2 is filed as `other` without
//!   a summary (the `documents.categorize` decision site is asked first, under
//!   its own privacy gate, as in Node). One without a level counts as 4.
//! - Provider-native OCR endpoints (`provider.ocr`) are not called; the OCR
//!   lane runs through `completeVision`.

use std::collections::BTreeMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine;
use octipus_agent::ChatModel;
use octipus_models::content::Content;
use octipus_models::image_lane::{ModelRow, bound_to};
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::vision::{VisionHost, VisionRequest, complete_vision, resolve_see};
use octipus_models::{Message, Request};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;

use crate::AppState;
use crate::agent_host::KeyedProvider;
use crate::install_host::InstallHost;

mod legacy_doc;

const RETRY_AFTER_ERROR: Duration = Duration::from_secs(15);
const PDF_MAX_PAGES: u32 = 50;
const PDF_OCR_MAX_PAGES: u32 = 20;

const CATEGORIES: [&str; 10] = [
    "invoices",
    "contracts",
    "reports",
    "correspondence",
    "technical",
    "receipts",
    "legal",
    "medical",
    "financial",
    "other",
];

const IMAGE_MIME_TYPES: [&str; 7] = [
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/tiff",
    "image/bmp",
    "image/webp",
    "image/avif",
];

const STRUCTURED_MIME_TYPES: [&str; 4] = [
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/msword",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.ms-powerpoint",
];

const OCR_PROMPT: &str = "<|grounding|>Convert the document to markdown.";

static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);
static CURRENT: Mutex<Option<String>> = Mutex::new(None);

/// `kick()`: a queued row is waiting.
pub(crate) fn kick() {
    WAKE.notify_one();
}

/// `currentDocumentId` of this process's worker.
pub(crate) fn current() -> Option<String> {
    CURRENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Boot: `getDocumentQueue().resume()`, then drain on every [`kick`].
pub(crate) async fn start(state: Arc<AppState>) {
    let Ok(db) = state.db().cloned() else {
        return;
    };
    loop {
        match drain(&state, &db).await {
            Ok(()) => WAKE.notified().await,
            Err(err) => {
                tracing::error!(%err, retry_in_ms = 15_000, "Could not claim the next document job");
                tokio::time::sleep(RETRY_AFTER_ERROR).await;
            }
        }
    }
}

struct Job {
    id: String,
    user_id: String,
    document_id: String,
}

/// `backgroundJobRepository.claimNext('document')`.
async fn claim(db: &PgPool) -> Result<Option<Job>, sqlx::Error> {
    let row: Option<(String, String, Option<String>)> = sqlx::query_as(
        "UPDATE background_jobs SET status = 'running', started_at = now(), updated_at = now()
          WHERE id = (SELECT id FROM background_jobs WHERE kind = 'document' AND status = 'queued'
                       ORDER BY seq LIMIT 1 FOR UPDATE SKIP LOCKED)
            AND status = 'queued'
          RETURNING id::text, user_id::text,
            CASE WHEN jsonb_typeof(payload -> 'documentId') = 'string' THEN payload ->> 'documentId' END",
    )
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(id, user_id, document_id)| Job {
        id,
        user_id,
        document_id: document_id.unwrap_or_default(),
    }))
}

/// `backgroundJobRepository.finish`: only a `running` row closes.
async fn finish(
    db: &PgPool,
    id: &str,
    status: &str,
    result_ref: Option<&str>,
    error: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE background_jobs SET status = $2, stage = CASE WHEN $2 = 'done' THEN 'done' ELSE stage END,
           result = NULL, result_ref = $3, error = $4, finished_at = now(), updated_at = now()
         WHERE id = $1::uuid AND status = 'running'",
    )
    .bind(id)
    .bind(status)
    .bind(result_ref)
    .bind(error)
    .execute(db)
    .await?
    .rows_affected();
    Ok(n > 0)
}

async fn drain(state: &Arc<AppState>, db: &PgPool) -> Result<(), sqlx::Error> {
    while let Some(job) = claim(db).await? {
        run_job(state, db, &job).await;
    }
    Ok(())
}

/// `DocumentQueue.run(job)`.
async fn run_job(state: &Arc<AppState>, db: &PgPool, job: &Job) {
    *CURRENT.lock().unwrap_or_else(PoisonError::into_inner) = Some(job.document_id.clone());
    tracing::info!(document_id = %job.document_id, job_id = %job.id, user_id = %job.user_id, "Processing document");
    let outcome: Result<(), String> = async {
        if job.document_id.is_empty() {
            return Err("document job has no documentId".into());
        }
        process(state, db, &job.document_id).await;
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT status::text, CASE WHEN jsonb_typeof(metadata -> 'error') = 'string'
               THEN metadata ->> 'error' ELSE (metadata -> 'error')::text END
               FROM documents WHERE id::text = $1",
        )
        .bind(&job.document_id)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
        let Some((status, error)) = row else {
            finish(db, &job.id, "cancelled", None, Some("Document deleted during processing"))
                .await
                .map_err(|e| e.to_string())?;
            tracing::info!(document_id = %job.document_id, "Document deleted during processing");
            return Ok(());
        };
        if status == "failed" {
            return Err(error.unwrap_or_else(|| "Document processing failed".into()));
        }
        let closed = finish(db, &job.id, "done", Some(&job.document_id), None)
            .await
            .map_err(|e| e.to_string())?;
        if !closed {
            tracing::warn!(document_id = %job.document_id, job_id = %job.id, "Document finished but its job was no longer running (swept by a restart?)");
        }
        tracing::info!(document_id = %job.document_id, "Document processing completed");
        Ok(())
    }
    .await;
    if let Err(message) = outcome {
        if let Err(e) = finish(db, &job.id, "error", None, Some(&message)).await {
            tracing::error!(err = %e, job_id = %job.id, "Could not record document job failure");
        }
        tracing::error!(err = %message, document_id = %job.document_id, "Document processing failed");
    }
    *CURRENT.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

// ── the processor ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Strategy {
    Text,
    Structured,
    Ocr,
}

/// Node's `path.extname`, lower-cased.
fn ext_of(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => base[i..].to_lowercase(),
    }
}

pub(crate) fn spreadsheet_mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xlsm" => "application/vnd.ms-excel.sheet.macroenabled.12",
        "xlsb" => "application/vnd.ms-excel.sheet.binary.macroenabled.12",
        _ => return None,
    })
}

fn is_spreadsheet(ext: &str, mime: &str) -> bool {
    spreadsheet_mime(ext.trim_start_matches('.')).is_some()
        || matches!(mime, "application/vnd.ms-excel")
        || mime.starts_with("application/vnd.openxmlformats-officedocument.spreadsheetml.")
        || mime.starts_with("application/vnd.ms-excel.sheet.")
}

/// `classifyFile(mimeType, filename)`.
fn classify(mime: &str, filename: &str) -> Strategy {
    if IMAGE_MIME_TYPES.contains(&mime) {
        return Strategy::Ocr;
    }
    let ext = ext_of(filename);
    if STRUCTURED_MIME_TYPES.contains(&mime)
        || [".docx", ".doc", ".pptx", ".ppt"].contains(&ext.as_str())
        || is_spreadsheet(&ext, &mime.to_ascii_lowercase())
    {
        return Strategy::Structured;
    }
    if mime == "application/pdf" {
        return Strategy::Ocr;
    }
    Strategy::Text
}

/// `isSubstantiveText`.
fn is_substantive(text: &str) -> bool {
    let t = text.trim();
    let len = t.chars().count();
    if len < 80 {
        return false;
    }
    let letters = t
        .chars()
        .filter(|c| c.is_ascii_alphabetic() || ('\u{c0}'..='\u{ff}').contains(c))
        .count();
    #[allow(clippy::cast_precision_loss)]
    let ratio = letters as f64 / len as f64;
    ratio > 0.5 && t.split_whitespace().count() >= 15
}

/// `cleanOcrOutput`.
fn clean_ocr(text: &str) -> String {
    let mut s = text.to_owned();
    for (open, close) in [("<|ref|>", "<|/ref|>"), ("<|det|>", "<|/det|>")] {
        while let Some(a) = s.find(open) {
            let Some(b) = s[a + open.len()..].find(close) else {
                break;
            };
            let inner = &s[a + open.len()..a + open.len() + b];
            if inner.contains('\n') {
                break;
            }
            s.replace_range(a..a + open.len() + b + close.len(), "");
        }
    }
    let mut out = String::new();
    let mut newlines = 0;
    for c in s.chars() {
        if c == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push(c);
            }
        } else {
            newlines = 0;
            out.push(c);
        }
    }
    out.trim().to_owned()
}

/// A document's row as the processor reads it.
struct Doc {
    user_id: String,
    workspace_id: Option<String>,
    original_name: String,
    mime_type: String,
    storage_path: String,
}

/// `(user, workspace, original name, mime type, storage path)`.
type DocRow = (String, Option<String>, String, String, String);

async fn find_doc(db: &PgPool, id: &str) -> Result<Option<Doc>, sqlx::Error> {
    let row: Option<DocRow> = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, original_name, mime_type, storage_path
           FROM documents WHERE id::text = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(
        |(user_id, workspace_id, original_name, mime_type, storage_path)| Doc {
            user_id,
            workspace_id,
            original_name,
            mime_type,
            storage_path,
        },
    ))
}

/// `documentRepository.updateStatus`.
async fn set_status(
    db: &PgPool,
    id: &str,
    status: &str,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE documents SET status = $2::document_status,
           metadata = CASE WHEN $3::text IS NULL THEN metadata ELSE jsonb_build_object('error', $3::text) END
         WHERE id::text = $1",
    )
    .bind(id)
    .bind(status)
    .bind(error.filter(|e| !e.is_empty()))
    .execute(db)
    .await
    .map(|_| ())
}

/// `CapabilityNotConfiguredError('ocr')`.
const OCR_OFF: &str = "Reading text from images is not configured on this install: it needs an OCR or vision model. An admin sets it up on the Topics page.";

struct Failed {
    message: String,
    capability: bool,
}

impl From<String> for Failed {
    fn from(message: String) -> Self {
        Self {
            message,
            capability: false,
        }
    }
}

/// Which models may read this document's content, by the level it has when they
/// are asked.
struct Gate {
    /// Protection is on.
    on: bool,
    db: PgPool,
    content: Content,
    rows: Vec<ModelConfigRow>,
}

impl Gate {
    async fn load(state: &AppState, db: &PgPool, content: Content) -> Self {
        let settings = match state.native.as_ref() {
            Some(n) => n.settings().current().await,
            None => None,
        };
        let on = settings.as_ref().is_some_and(|s| {
            crate::routes::tool_registry::modules_on(&s.modules_enabled).contains("protection")
        });
        let mut rows = ModelRegistry::new(db.clone())
            .get_all_models()
            .await
            .unwrap_or_default();
        if let Some(s) = &settings {
            crate::protection_policy::Policy::read(|key| s.service.get(key).cloned())
                .sort(&mut rows);
        }
        Self {
            on,
            db: db.clone(),
            content,
            rows,
        }
    }

    /// The gate of a conversation at `level` (`None`: protection is off).
    async fn of_session(db: &PgPool, level: Option<i64>) -> Result<Self, String> {
        let rows = ModelRegistry::new(db.clone())
            .get_all_models()
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self {
            on: level.is_some(),
            db: db.clone(),
            content: Content::of_level(level),
            rows,
        })
    }

    /// Its level now.
    async fn level(&self) -> i64 {
        crate::protection_policy::level_of(&self.db, &self.content).await
    }

    /// Whether only models that run locally may read it.
    async fn local_only(&self) -> bool {
        self.on && self.level().await >= 2
    }

    async fn admits_name(&self, name: &str) -> bool {
        self.rows
            .iter()
            .any(|r| r.name == name && crate::routes::voice::speech::runs_locally(r))
            || !self.local_only().await
    }

    /// `row` when it may read the content.
    async fn admitted(&self, row: Option<ModelRow>) -> Option<ModelRow> {
        let row = row?;
        self.admits_name(&row.name).await.then_some(row)
    }

    /// [`Self::text_row`] for the next call; `None`: the install has no model.
    ///
    /// # Errors
    /// The document stays on local models, and none is set up.
    async fn reader(
        &self,
        default: Option<ModelConfigRow>,
    ) -> Result<Option<ModelConfigRow>, String> {
        let bound = default.is_some();
        let row = self.text_row(default).await;
        let level = self.level().await;
        if bound && row.is_none() && level >= crate::protection_policy::CONFIDENTIAL {
            return Err(crate::protection_policy::refusal_for(
                &self.content,
                level,
                "no local model is set up to sort and summarize it",
            ));
        }
        Ok(row)
    }

    /// The text row: the default unless it must stay local.
    async fn text_row(&self, default: Option<ModelConfigRow>) -> Option<ModelConfigRow> {
        let d = default?;
        if self.admits_name(&d.name).await {
            return Some(d);
        }
        self.rows
            .iter()
            .find(|r| {
                r.is_enabled
                    && crate::routes::voice::speech::runs_locally(r)
                    && !r.model_id.to_lowercase().contains("embed")
            })
            .cloned()
    }
}

/// `DocumentProcessor.process(documentId)`.
pub(crate) async fn process(state: &Arc<AppState>, db: &PgPool, id: &str) {
    let found = find_doc(db, id).await;
    let Ok(Some(doc)) = found else {
        let err = found.err().map(|e| e.to_string());
        tracing::error!(?err, document_id = id, "Document not found");
        return;
    };
    tracing::info!(document_id = id, filename = %doc.original_name, mime_type = %doc.mime_type, "Processing document");
    let result = process_doc(state, db, id, &doc).await;
    if let Err(f) = result {
        if f.capability {
            tracing::info!(
                document_id = id,
                capability = "ocr",
                "Document stored; text not extracted (not configured)"
            );
        } else {
            tracing::error!(err = %f.message, document_id = id, "Document processing failed");
        }
        let message = if f.capability {
            f.message
        } else {
            format!("Error: {}", f.message)
        };
        if let Err(err) = set_status(db, id, "failed", Some(&message)).await {
            tracing::error!(%err, document_id = id, "Could not mark the document failed");
        }
    }
}

async fn process_doc(
    state: &Arc<AppState>,
    db: &PgPool,
    id: &str,
    doc: &Doc,
) -> Result<(), Failed> {
    let e = |e: sqlx::Error| Failed::from(e.to_string());
    set_status(db, id, "processing", None).await.map_err(e)?;
    let strategy = classify(&doc.mime_type, &doc.original_name);
    tracing::info!(document_id = id, ?strategy, "Extraction strategy selected");
    let carries = Content::of_document(id);
    let gate = Gate::load(state, db, carries.clone()).await;
    let path = FsPath::new(&doc.storage_path);
    let text = match strategy {
        Strategy::Structured => {
            extract_structured(path, &doc.original_name, &doc.mime_type).await?
        }
        Strategy::Ocr if doc.mime_type == "application/pdf" => {
            if let Ok(Some(text)) = pdf_text(path).await {
                text
            } else {
                let host = InstallHost::load(state).await.map_err(Failed::from)?;
                scanned_pdf(&host, &gate, path, &doc.user_id).await?
            }
        }
        Strategy::Ocr => {
            let host = InstallHost::load(state).await.map_err(Failed::from)?;
            process_image(&host, &gate, path, &doc.user_id).await?
        }
        Strategy::Text => read_text(path).await?,
    };
    if text.trim().is_empty() {
        let hint = if strategy == Strategy::Ocr {
            "For images/PDFs, configure a model with topic \"ocr\" or \"vision\" on the Models page. Providers with a native OCR endpoint (e.g. mistral-ocr-latest) handle PDFs directly; otherwise install poppler (pdftoppm) so scanned pages can be rendered for OCR."
        } else {
            "The file appears empty or unreadable."
        };
        return Err(format!(
            "No text could be extracted from {}. {hint}",
            doc.original_name
        )
        .into());
    }
    let default = ModelRegistry::new(db.clone())
        .get_default_model()
        .await
        .ok()
        .flatten();
    let model = gate.reader(default.clone()).await?;
    let category = categorize(
        state,
        model.as_ref(),
        &text,
        &doc.original_name,
        &doc.user_id,
        &carries,
    )
    .await;
    let model = gate.reader(default).await?;
    let summary = summarize(
        state,
        model.as_ref(),
        &text,
        &doc.original_name,
        &doc.user_id,
        &carries,
    )
    .await;
    let image_derived = strategy == Strategy::Ocr && doc.mime_type != "application/pdf";
    let new_path = move_to_category(path, &category).await;
    let purpose = if image_derived {
        "image_description"
    } else {
        "document"
    };
    let metadata = Map::from_iter([("filePath".into(), doc.original_name.clone().into())]);
    // With its text goes the note that it is not in the search index yet: a
    // restart in between loses neither.
    let mut tx = db.begin().await.map_err(e)?;
    sqlx::query(
        "UPDATE documents SET category = $2, ocr_text = $3, summary = $4, status = 'completed',
           storage_path = $5, processed_at = now() WHERE id::text = $1",
    )
    .bind(id)
    .bind(&category)
    .bind(&text)
    .bind(&summary)
    .bind(new_path.to_string_lossy().as_ref())
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    if crate::pipeline::workspace::is_uuid(&doc.user_id) {
        let whose = (doc.user_id.as_str(), doc.workspace_id.as_deref());
        crate::note_embed::document_later(&mut *tx, id, whose, purpose, &metadata, None)
            .await
            .map_err(e)?;
    }
    tx.commit().await.map_err(e)?;
    // Last: whatever becomes of the index, the text is there.
    index(db, doc, id, &text, (purpose, &metadata), &carries).await?;
    tracing::info!(
        document_id = id,
        category,
        text_length = text.len(),
        "Document processed successfully"
    );
    Ok(())
}

/// The text a document holds without a model reading it: a PDF's text layer
/// or an Office file's content. `None`: a PDF without one (a scan).
///
/// # Errors
/// A file that cannot be read, or no `pdftotext` to read a PDF.
pub(crate) async fn stored_text(
    path: &FsPath,
    mime: &str,
    name: &str,
) -> Result<Option<String>, String> {
    if mime == "application/pdf" {
        return pdf_text(path).await;
    }
    extract_structured(path, name, mime)
        .await
        .map(Some)
        .map_err(|f| f.message)
}

/// `documentProcessor.extractText`: the text of a file for a turn's tool,
/// read by a model where the file holds none, within the conversation's
/// protection `level`.
///
/// # Errors
/// The file cannot be read, or no model may read it.
pub(crate) async fn text_for_turn(
    host: &InstallHost,
    path: &FsPath,
    mime: &str,
    name: &str,
    user: &str,
    level: Option<i64>,
) -> Result<String, String> {
    let gate = async || Gate::of_session(host.db(), level).await;
    let read = match classify(mime, name) {
        Strategy::Structured => extract_structured(path, name, mime).await,
        Strategy::Text => read_plain(path, name).await,
        Strategy::Ocr if mime == "application/pdf" => match pdf_text(path).await {
            Ok(Some(text)) => Ok(text),
            _ => scanned_pdf(host, &gate().await?, path, user).await,
        },
        Strategy::Ocr => process_image(host, &gate().await?, path, user).await,
    };
    read.map_err(|f| f.message)
}

/// The text of a file no strategy claims; a binary one is refused, not
/// shown as garbage.
async fn read_plain(path: &FsPath, name: &str) -> Result<String, Failed> {
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err(format!("{name} is a binary file: it has no text to read.").into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn read_text(path: &FsPath) -> Result<String, Failed> {
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ── Office formats ───────────────────────────────────────────────────────

async fn extract_structured(path: &FsPath, filename: &str, mime: &str) -> Result<String, Failed> {
    let ext = ext_of(filename);
    if ext == ".ppt" {
        return Err(
            "Legacy .ppt binary format is not supported. Convert the file to .pptx and re-upload."
                .to_owned()
                .into(),
        );
    }
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    let display = path.display().to_string();
    let filename = filename.to_owned();
    let mime = mime.to_owned();
    tokio::task::spawn_blocking(move || {
        if ext == ".doc" {
            legacy_doc::doc_text(&bytes, &display)
        } else if ext == ".docx" || mime.contains("wordprocessing") {
            docx_text(&bytes)
                .and_then(|t| non_empty(&t, &format!("mammoth produced no text for {display}")))
        } else if is_spreadsheet(&ext, &mime.to_ascii_lowercase()) {
            sheet_text(bytes, &filename)
        } else if ext == ".pptx" || mime.contains("presentation") || mime.contains("powerpoint") {
            pptx_text(&bytes).and_then(|t| {
                non_empty(
                    &t,
                    &format!("No text extracted from presentation {display}"),
                )
            })
        } else {
            Err(format!(
                "Unsupported structured format: {filename_owned} (mime={m})",
                filename_owned = display,
                m = if mime.is_empty() { "unknown" } else { &mime }
            ))
        }
    })
    .await
    .map_err(|e| Failed::from(e.to_string()))?
    .map_err(Failed::from)
}

fn non_empty(t: &str, err: &str) -> Result<String, String> {
    let t = t.trim().to_owned();
    if t.is_empty() {
        Err(err.to_owned())
    } else {
        Ok(t)
    }
}

/// The most one docx/pptx part may expand to.
const ZIP_ENTRY_MAX: u64 = 32 << 20;
/// The most all parts read from one docx/pptx may expand to together.
const ZIP_TOTAL_MAX: u64 = 128 << 20;

/// One part of an Office zip, read within the per-part cap and what is left
/// of the document's `budget`. `Ok(None)`: no such part (or not text);
/// `Err`: the part expands beyond a cap.
fn zip_entry(
    zip: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    name: &str,
    budget: &mut u64,
) -> Result<Option<String>, String> {
    use std::io::Read;
    let Ok(f) = zip.by_name(name) else {
        return Ok(None);
    };
    let limit = ZIP_ENTRY_MAX.min(*budget);
    let too_big = || {
        format!(
            "{name} expands beyond the {} MB extraction limit",
            limit >> 20
        )
    };
    if f.size() > limit {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    // The declared size can lie: read one byte past the limit to find out.
    if f.take(limit + 1).read_to_end(&mut bytes).is_err() {
        return Ok(None);
    }
    let read = bytes.len() as u64;
    if read > limit {
        return Err(too_big());
    }
    *budget -= read;
    Ok(String::from_utf8(bytes).ok())
}

/// The paragraphs of a `WordprocessingML` or `DrawingML` part: `(style, text)`.
fn paragraphs(xml: &str, para: &[u8], text: &[u8]) -> Vec<(Option<String>, String)> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut out = Vec::new();
    let mut current: Option<(Option<String>, String)> = None;
    let mut in_text = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) if e.name().as_ref() == para => {
                current = Some((None, String::new()));
            }
            Ok(Event::Start(e)) if e.name().as_ref() == text => in_text = true,
            Ok(Event::Empty(e))
                if e.name().as_ref() == b"w:pStyle" || e.name().as_ref() == b"w:numPr" =>
            {
                if let Some((style, _)) = current.as_mut() {
                    if e.name().as_ref() == b"w:numPr" {
                        style.get_or_insert_with(|| "List".into());
                    } else if let Some(v) = e.try_get_attribute("w:val").ok().flatten() {
                        *style = Some(String::from_utf8_lossy(&v.value).into_owned());
                    }
                }
            }
            Ok(Event::Start(e)) if e.name().as_ref() == b"w:numPr" => {
                if let Some((style, _)) = current.as_mut() {
                    style.get_or_insert_with(|| "List".into());
                }
            }
            Ok(Event::Empty(e)) if matches!(e.name().as_ref(), b"w:tab") => {
                if let Some((_, t)) = current.as_mut() {
                    t.push('\t');
                }
            }
            Ok(Event::Empty(e)) if matches!(e.name().as_ref(), b"w:br" | b"a:br") => {
                if let Some((_, t)) = current.as_mut() {
                    t.push('\n');
                }
            }
            Ok(Event::Text(t)) if in_text => {
                if let Some((_, s)) = current.as_mut() {
                    s.push_str(
                        &t.decode()
                            .map(std::borrow::Cow::into_owned)
                            .unwrap_or_default(),
                    );
                }
            }
            Ok(Event::GeneralRef(r)) if in_text => {
                if let Some((_, s)) = current.as_mut() {
                    let name = String::from_utf8_lossy(r.as_ref()).into_owned();
                    let c = match name.as_str() {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        n => n
                            .strip_prefix("#x")
                            .and_then(|h| u32::from_str_radix(h, 16).ok())
                            .or_else(|| n.strip_prefix('#').and_then(|d| d.parse().ok()))
                            .and_then(char::from_u32),
                    };
                    if let Some(c) = c {
                        s.push(c);
                    }
                }
            }
            Ok(Event::End(e)) if e.name().as_ref() == text => in_text = false,
            Ok(Event::End(e)) if e.name().as_ref() == para => {
                if let Some(p) = current.take() {
                    out.push(p);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// docx: paragraphs, `Heading N` styles as `#` headings, numbered/bulleted
/// paragraphs as `-` items.
// ponytail: mammoth's full markdown (bold/italic, tables, links) is not
// reproduced; extend `paragraphs` when a consumer needs it.
fn docx_text(bytes: &[u8]) -> Result<String, String> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let mut budget = ZIP_TOTAL_MAX;
    let xml = zip_entry(&mut zip, "word/document.xml", &mut budget)?
        .ok_or("word/document.xml is missing")?;
    let mut lines = Vec::new();
    for (style, text) in paragraphs(&xml, b"w:p", b"w:t") {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let heading = style
            .as_deref()
            .and_then(|s| {
                s.strip_prefix("Heading")
                    .or_else(|| s.strip_prefix("heading"))
            })
            .and_then(|n| n.trim().parse::<usize>().ok())
            .filter(|n| (1..=6).contains(n));
        lines.push(match (heading, style.as_deref()) {
            (Some(n), _) => format!("{} {text}", "#".repeat(n)),
            (None, Some("Title")) => format!("# {text}"),
            (None, Some(s)) if s == "List" || s.starts_with("List") => format!("- {text}"),
            _ => text.to_owned(),
        });
    }
    Ok(lines.join("\n\n"))
}

/// pptx: `## Slide N`, each slide's paragraphs, then its notes.
fn pptx_text(bytes: &[u8]) -> Result<String, String> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let number = |name: &str, prefix: &str| -> Option<usize> {
        name.strip_prefix(prefix)?
            .strip_suffix(".xml")?
            .parse()
            .ok()
    };
    let names: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok().map(std::borrow::Cow::into_owned))
        .collect();
    let mut slides: Vec<(usize, String)> = names
        .iter()
        .filter_map(|n| number(n, "ppt/slides/slide").map(|i| (i, n.clone())))
        .collect();
    slides.sort_by_key(|(i, _)| *i);
    let mut budget = ZIP_TOTAL_MAX;
    let mut notes = std::collections::HashMap::new();
    for (i, name) in names
        .iter()
        .filter_map(|n| number(n, "ppt/notesSlides/notesSlide").map(|i| (i, n.clone())))
    {
        let Some(xml) = zip_entry(&mut zip, &name, &mut budget)? else {
            continue;
        };
        let texts: Vec<String> = paragraphs(&xml, b"a:p", b"a:t")
            .into_iter()
            .map(|(_, t)| t.trim().to_owned())
            .filter(|t| !t.is_empty() && !t.bytes().all(|b| b.is_ascii_digit()))
            .collect();
        if !texts.is_empty() {
            notes.insert(i, texts.join(" "));
        }
    }
    let mut sections = Vec::new();
    for (idx, (_, name)) in slides.iter().enumerate() {
        let n = idx + 1;
        let xml = zip_entry(&mut zip, name, &mut budget)?.unwrap_or_default();
        sections.push(format!("## Slide {n}"));
        sections.push(String::new());
        let body: Vec<String> = paragraphs(&xml, b"a:p", b"a:t")
            .into_iter()
            .map(|(_, t)| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        if !body.is_empty() {
            sections.push(body.join("\n\n"));
        }
        if let Some(note) = notes.get(&n) {
            sections.push(String::new());
            sections.push(format!("**Notes:** {note}"));
        }
        sections.push(String::new());
    }
    Ok(sections.join("\n"))
}

/// One cell as `renderCell` writes it.
fn render_cell(c: &calamine::Data) -> String {
    use calamine::{Data, DataType};
    let s = match c {
        Data::Empty => return String::new(),
        Data::String(s) => s.clone(),
        Data::Float(f) => octipus_models::js::number_to_string(*f),
        #[allow(clippy::cast_precision_loss)]
        Data::Int(i) => octipus_models::js::number_to_string(*i as f64),
        Data::Bool(b) => b.to_string(),
        Data::DateTime(_) | Data::DateTimeIso(_) => c.as_datetime().map_or_else(
            || c.to_string(),
            |d| d.and_utc().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        ),
        other => other.to_string(),
    };
    s.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace(['\n', '\r', '\u{2028}', '\u{2029}'], " ")
}

/// Extract every worksheet before releasing any of the workbook's text.
fn sheet_text(bytes: Vec<u8>, filename: &str) -> Result<String, String> {
    use calamine::SheetType;
    use octipus_tools::data::sheets::{Book, SheetError};
    let incomplete = |reason: &str| format!("Spreadsheet {filename:?} is incomplete. {reason}");
    let mut book = Book::open(bytes).map_err(|e| incomplete(&e.to_string()))?;
    let mut sections = vec![format!("# Workbook: {filename:?}\n")];
    let mut failures = Vec::new();
    let mut has_rows = false;
    for sheet in book.sheet_metadata().to_vec() {
        let name = &sheet.name;
        sections.push(format!("## Sheet: {name:?}\n"));
        if !matches!(sheet.typ, SheetType::WorkSheet | SheetType::MacroSheet) {
            sections.push("Non-worksheet tab. Excluded from cell extraction.\n".to_owned());
            continue;
        }
        let rows = match book.rows(name) {
            Ok(rows) => rows,
            Err(error) => {
                failures.push(format!("{name:?} ({error})"));
                if error == SheetError::TooLarge {
                    return Err(incomplete(&format!(
                        "Stopped at the workbook size limit. Unreadable sheets: {}.",
                        failures.join(", ")
                    )));
                }
                continue;
            }
        };
        if let Some(table) = sheet_table(rows) {
            has_rows = true;
            sections.push(table);
        } else {
            sections.push("No populated rows.\n".to_owned());
        }
    }
    if !failures.is_empty() {
        return Err(incomplete(&format!(
            "Unreadable sheets: {}.",
            failures.join(", ")
        )));
    }
    if !has_rows {
        return Err(format!(
            "Spreadsheet {filename:?} contains no readable data"
        ));
    }
    Ok(sections.join("\n").trim_end().to_owned())
}

type RenderedRow = (u64, BTreeMap<u32, String>);

fn sheet_table(rows: octipus_tools::data::sheets::Rows) -> Option<String> {
    use octipus_tools::data::sheets::column_letters;
    use std::fmt::Write as _;

    let rows: Vec<_> = rows
        .into_iter()
        .filter_map(|(row_number, row)| {
            let cells: BTreeMap<_, _> = row
                .iter()
                .map(|(&at, cell)| (at, render_cell(cell)))
                .filter(|(_, text)| !text.is_empty())
                .collect();
            (!cells.is_empty()).then_some((u64::from(row_number) + 1, cells))
        })
        .collect();
    let first = rows
        .iter()
        .filter_map(|(_, r)| r.keys().next())
        .min()
        .copied()?;
    let last = rows
        .iter()
        .filter_map(|(_, r)| r.keys().next_back())
        .max()
        .copied()?;
    let ((header_row, header), body) = rows.split_first()?;
    let columns = (last - first) as usize + 1;
    let separator = 1 + " --- |".len() * (columns + 1);
    let header_budget = octipus_rag::SOFT_MAX_CHARS / 4;
    if separator >= header_budget {
        return Some(sheet_cells(&rows));
    }
    let mut table = format!("| Source row (header row {header_row}) |");
    for col in first..=last {
        let letter = column_letters(col as usize);
        if let Some(value) = header.get(&col) {
            let _ = write!(table, " {value} [{letter}] |");
        } else {
            let _ = write!(table, " {letter} |");
        }
    }
    // The chunker only repeats headers up to a quarter of a chunk. A row
    // that exceeds the space below the header can also lose its coordinates.
    let header_size = table.len() + 1 + separator;
    let fits = header_size <= header_budget
        && body.iter().all(|(row_number, cells)| {
            let row_size = 4
                + row_number.to_string().len()
                + 3 * columns
                + cells.values().map(String::len).sum::<usize>();
            header_size + 1 + row_size <= octipus_rag::SOFT_MAX_CHARS / 2
        });
    if !fits {
        return Some(sheet_cells(&rows));
    }
    table.push('\n');
    table.push('|');
    for _ in 0..=columns {
        table.push_str(" --- |");
    }
    table.push('\n');
    for (row_number, cells) in body {
        let _ = write!(table, "| {row_number} |");
        for col in first..=last {
            let value = cells.get(&col).map_or("", String::as_str);
            let _ = write!(table, " {value} |");
        }
        table.push('\n');
    }
    Some(table)
}

/// Each cell or fragment fits in a search chunk with its own address.
fn sheet_cells(rows: &[RenderedRow]) -> String {
    use octipus_tools::data::sheets::column_letters;
    use std::fmt::Write as _;

    let fragment_bytes = octipus_rag::SOFT_MAX_CHARS / 2 - 64;
    let mut text = String::new();
    for (row, cells) in rows {
        for (&col, value) in cells {
            let col = column_letters(col as usize);
            let mut rest = value.as_str();
            let mut part = 1;
            while !rest.is_empty() {
                let end = rest.floor_char_boundary(fragment_bytes);
                let (fragment, remainder) = rest.split_at(end);
                if part == 1 {
                    let _ = write!(text, "{col}{row}: {fragment}\n\n");
                } else {
                    let _ = write!(text, "{col}{row} (part {part}): {fragment}\n\n");
                }
                rest = remainder;
                part += 1;
            }
        }
    }
    text
}

/// What each reader makes of one Office file, for `crate::hostile`.
#[cfg(test)]
pub(crate) fn office_texts(bytes: &[u8]) -> [Result<String, String>; 3] {
    let docx = docx_text(bytes);
    let pptx = pptx_text(bytes);
    let some = |t: Result<String, String>| t.and_then(|t| non_empty(&t, "empty"));
    [
        some(docx),
        some(pptx),
        sheet_text(bytes.to_vec(), "test.xlsx"),
    ]
}

// ── PDF and images ───────────────────────────────────────────────────────

async fn run_tool(cmd: &str, args: &[&str], timeout: Duration) -> Option<std::process::Output> {
    let child = tokio::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(timeout, child).await.ok()?.ok()
}

/// How many pages the PDF at `path` has; `None` when it cannot be read.
pub(crate) async fn pdf_pages(path: &FsPath) -> Option<u32> {
    let out = run_tool(
        "pdfinfo",
        &[&path.to_string_lossy()],
        Duration::from_secs(10),
    )
    .await?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("Pages:")?.trim().parse().ok())
}

/// A PDF's text layer; `None` for a scan.
///
/// # Errors
/// `pdftotext` is missing or cannot read the file: that is not a scan.
async fn pdf_text(path: &FsPath) -> Result<Option<String>, String> {
    let p = path.to_string_lossy();
    let last = PDF_MAX_PAGES.to_string();
    let Some(out) = run_tool(
        "pdftotext",
        &["-layout", "-enc", "UTF-8", "-l", &last, &p, "-"],
        Duration::from_secs(30),
    )
    .await
    else {
        tracing::warn!(file = %p, "pdftotext is not installed or did not finish");
        return Err(
            "pdftotext, which reads PDFs, is not installed on the server or did not finish (install poppler-utils)"
                .into(),
        );
    };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.chars().count() > 50 {
        return Ok(Some(match pdf_pages(path).await {
            Some(n) if n > PDF_MAX_PAGES => format!(
                "{text}\n\n[Truncated: pages {}–{n} of {n} were not extracted ({PDF_MAX_PAGES}-page limit).]",
                PDF_MAX_PAGES + 1
            ),
            _ => text,
        }));
    }
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why
            .lines()
            .next()
            .unwrap_or("unknown error")
            .trim()
            .to_owned();
        tracing::warn!(file = %p, %why, "pdftotext failed");
        return Err(why);
    }
    Ok(None)
}

/// A PDF without a text layer, read page by page through the OCR or Vision lane.
async fn scanned_pdf(
    host: &InstallHost,
    gate: &Gate,
    path: &FsPath,
    user: &str,
) -> Result<String, Failed> {
    let (row, ocr) = match VisionHost::topic_row(host, "ocr")
        .await
        .filter(|r| bound_to(r, "ocr"))
    {
        Some(r) => (r, true),
        None => match resolve_see(host, None, Some(user)).await {
            Ok(r) => (r, false),
            Err(_) => return Err(capability_off()),
        },
    };
    if !gate.admits_name(&row.name).await {
        return Err(capability_off());
    }
    if run_tool("pdftoppm", &["-v"], Duration::from_secs(3))
        .await
        .is_none()
    {
        return Err("Scanned/image-only PDF detected, but pdftoppm is not installed. Install poppler (e.g. `choco install poppler` on Windows, `brew install poppler` on macOS, `apt-get install poppler-utils` on Linux) so pages can be rendered for OCR.".to_owned().into());
    }
    ocr_pdf(host, gate, &row, ocr, path, user)
        .await
        .map_err(Failed::from)
}

fn capability_off() -> Failed {
    Failed {
        message: OCR_OFF.into(),
        capability: true,
    }
}

/// `ocrPdfWithPdftoppm`.
async fn ocr_pdf(
    host: &InstallHost,
    gate: &Gate,
    row: &ModelRow,
    ocr: bool,
    path: &FsPath,
    user: &str,
) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("pdf-ocr-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| e.to_string())?;
    let result = async {
        let prefix = dir.join("page");
        let last = PDF_OCR_MAX_PAGES.to_string();
        let out = run_tool(
            "pdftoppm",
            &[
                "-png",
                "-r",
                "200",
                "-l",
                &last,
                &path.to_string_lossy(),
                &prefix.to_string_lossy(),
            ],
            Duration::from_mins(2),
        )
        .await
        .ok_or("pdftoppm failed with status null: unknown")?;
        if !out.status.success() {
            return Err(format!(
                "pdftoppm failed with status {}: {}",
                out.status.code().map_or("null".into(), |c| c.to_string()),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "png"))
            .collect();
        files.sort();
        if files.is_empty() {
            return Err("pdftoppm produced no output files".into());
        }
        let prompt = if ocr {
            OCR_PROMPT
        } else {
            "Transcribe all text from this document page. Preserve layout where reasonable."
        };
        let mut pages = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let Ok(bytes) = tokio::fs::read(f).await else {
                continue;
            };
            match vision(host, gate, row, prompt, &bytes, "image/png", user).await {
                Ok(t) => {
                    let t = clean_ocr(&t);
                    if t.chars().count() > 5 {
                        pages.push(format!("--- Page {} ---\n{t}", i + 1));
                    }
                }
                Err(err) => tracing::warn!(%err, page = i + 1, "OCR failed for PDF page"),
            }
        }
        if pages.is_empty() {
            return Err(format!(
                "Vision model \"{}\" returned no text for any of the {} rendered page(s)",
                row.model_id,
                files.len()
            ));
        }
        Ok(pages.join("\n\n"))
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    result
}

async fn vision(
    host: &InstallHost,
    gate: &Gate,
    row: &ModelRow,
    prompt: &str,
    bytes: &[u8],
    mime: &str,
    user: &str,
) -> Result<String, String> {
    // For each page: somebody can classify the document while it is read.
    if !gate.admits_name(&row.name).await {
        return Err(crate::protection_policy::refusal_for(
            &gate.content,
            gate.level().await,
            &format!("{} is not a local model", row.model_id),
        ));
    }
    complete_vision(
        host,
        row,
        &VisionRequest {
            prompt: prompt.into(),
            image_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
            mime_type: Some(mime.into()),
            user_id: Some(user.into()),
            funding: Some("install".into()),
            ..VisionRequest::default()
        },
    )
    .await
}

/// `prepareImage`: PNG/JPEG as is, anything else through `ImageMagick` when present.
async fn prepare_image(path: &FsPath) -> Result<(Vec<u8>, String), String> {
    let ext = ext_of(&path.to_string_lossy());
    let original = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    let mime = match ext.as_str() {
        ".jpg" | ".jpeg" => "image/jpeg",
        ".webp" => "image/webp",
        ".tiff" => "image/tiff",
        ".bmp" => "image/bmp",
        ".avif" => "image/avif",
        ".heic" => "image/heic",
        ".heif" => "image/heif",
        _ => "image/png",
    };
    if matches!(ext.as_str(), ".png" | ".jpg" | ".jpeg") {
        return Ok((original, mime.into()));
    }
    let out = std::env::temp_dir().join(format!("ocr-convert-{}.png", uuid::Uuid::new_v4()));
    let src = path.to_string_lossy();
    let dst = out.to_string_lossy();
    for bin in ["magick", "convert"] {
        if run_tool(bin, &[&src, &dst], Duration::from_secs(15))
            .await
            .is_some_and(|o| o.status.success())
        {
            let converted = tokio::fs::read(&out).await;
            let _ = tokio::fs::remove_file(&out).await;
            if let Ok(png) = converted {
                return Ok((png, "image/png".into()));
            }
            break;
        }
    }
    tracing::warn!(
        ext,
        "No ImageMagick available — sending original image format to vision model"
    );
    Ok((original, mime.into()))
}

/// `processImage`: OCR lane first, the vision lane when OCR found no
/// substantive text, else the configured direct OCR endpoint.
async fn process_image(
    host: &InstallHost,
    gate: &Gate,
    path: &FsPath,
    user: &str,
) -> Result<String, Failed> {
    let (bytes, mime) = prepare_image(path).await.map_err(Failed::from)?;
    let mut parts = Vec::new();
    let mut ocr_yielded = false;
    let ocr_row = VisionHost::topic_row(host, "ocr")
        .await
        .filter(|r| bound_to(r, "ocr"));
    let ocr_row = gate.admitted(ocr_row).await;
    if let Some(row) = &ocr_row {
        match vision(host, gate, row, OCR_PROMPT, &bytes, &mime, user).await {
            Ok(t) => {
                let t = clean_ocr(&t);
                if is_substantive(&t) {
                    ocr_yielded = true;
                }
                if t.chars().count() > 5 {
                    parts.push(format!("[Extracted Text]\n{t}"));
                }
            }
            Err(err) => tracing::warn!(%err, model = %row.model_id, "OCR extraction failed"),
        }
    }
    let endpoint = host.setting("workspace.ocrEndpoint");
    let endpoint_model = host.setting("workspace.ocrModel");
    let vision_row = resolve_see(host, None, Some(user)).await.ok();
    let vision_row = gate.admitted(vision_row).await;
    if let (Some(row), false) = (&vision_row, ocr_yielded) {
        match vision(host, gate, row, "Describe this image in detail. What does it show? Include all visible details, objects, text, colors, and layout.", &bytes, &mime, user).await {
            Ok(d) if !d.trim().is_empty() => parts.push(format!("[Image Description]\n{}", d.trim())),
            Ok(_) => {}
            Err(err) => tracing::warn!(%err, model = %row.model_id, "Vision analysis failed"),
        }
    }
    if !parts.is_empty() {
        return Ok(parts.join("\n\n"));
    }
    if let Some(row) = ocr_row.as_ref().or(vision_row.as_ref()) {
        return vision(
            host,
            gate,
            row,
            "Describe this image and extract any text content.",
            &bytes,
            &mime,
            user,
        )
        .await
        .map_err(Failed::from);
    }
    if let (Some(url), Some(model)) = (endpoint, endpoint_model) {
        if gate.local_only().await {
            return Err(capability_off());
        }
        tracing::warn!(
            model,
            url,
            "No ocr/vision model in registry, falling back to direct OCR endpoint"
        );
        let res = reqwest::Client::new()
            .post(format!("{url}/api/generate"))
            .json(&json!({ "model": model, "prompt": OCR_PROMPT, "images": [base64::engine::general_purpose::STANDARD.encode(&bytes)], "stream": false }))
            .send()
            .await
            .map_err(|e| Failed::from(e.to_string()))?;
        if !res.status().is_success() {
            let s = res.status();
            return Err(format!(
                "OCR request failed: {} {}",
                s.as_u16(),
                s.canonical_reason().unwrap_or_default()
            )
            .into());
        }
        let v: Value = res.json().await.map_err(|e| Failed::from(e.to_string()))?;
        return Ok(v
            .get("response")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned());
    }
    Err(capability_off())
}

// ── categorise, summarise, index, file ───────────────────────────────────

fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

#[allow(clippy::too_many_arguments)] // one call's whole shape
async fn complete(
    state: &Arc<AppState>,
    row: &ModelConfigRow,
    system: &str,
    user_text: String,
    temperature: f64,
    max_tokens: u32,
    user: &str,
    carries: &Content,
) -> Result<String, String> {
    let mut extra = Map::new();
    extra.insert("think".into(), false.into());
    let req = Request {
        model: row.model_id.clone(),
        messages: vec![Message::system(system.to_owned()), Message::user(user_text)],
        temperature: Some(temperature),
        max_tokens: Some(max_tokens),
        extra_body: extra,
        user_id: Some(user.to_owned()),
        ..Request::default()
    };
    let done = KeyedProvider::new(state, row.clone(), carries.clone())
        .complete(&req)
        .await
        .map_err(|e| e.message)?;
    let u = &done.usage;
    let logged = ModelRegistry::new(state.db().map_err(|e| e.to_string())?.clone())
        .log_usage_with_cost(
            &octipus_models::registry::UsageCall {
                user_id: user,
                model_name: &row.model_id,
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                provider: Some(&row.provider),
                lookup_by_model_id: true,
            },
            octipus_models::UsageOptions {
                request_type: Some("chat".into()),
                metadata: json!({
                    "provider": row.provider,
                    "actualModel": done.model,
                    "requestId": done.request_id,
                    "reasoningTokens": u.reasoning_tokens,
                    "incomplete": false,
                    "unattributed": false,
                })
                .as_object()
                .cloned(),
                cached_input_tokens: u.cache_read_tokens,
                cache_creation_tokens: Some(u.cache_creation_tokens),
                reported_cost: u.reported_cost.map(|c| json!(c)),
                usage_available: Some(u.available),
                funding: Some(octipus_models::Funding::Install),
                ..Default::default()
            },
        )
        .await;
    if let Err(err) = logged {
        tracing::error!(%err, "Usage persistence failed");
    }
    Ok(done.content)
}

/// The category a classifier answer names (`llmCategorize`'s matching).
fn category_of(answer: &str) -> &'static str {
    let a = answer.trim().to_lowercase();
    CATEGORIES
        .iter()
        .find(|c| **c == a)
        .or_else(|| CATEGORIES.iter().find(|c| a.contains(**c)))
        .copied()
        .unwrap_or("other")
}

/// `CATEGORY_CRITERIA`.
const CATEGORY_CRITERIA: [(&str, &str); 10] = [
    ("invoices", "a bill requesting payment"),
    (
        "contracts",
        "an agreement between parties, signed or to be signed",
    ),
    ("reports", "a report, analysis or study"),
    ("correspondence", "a letter or message addressed to someone"),
    (
        "technical",
        "technical documentation, manuals, specifications, code",
    ),
    ("receipts", "proof of a payment already made"),
    (
        "legal",
        "court, authority or legal documents that are not contracts",
    ),
    ("medical", "health records, prescriptions, medical findings"),
    (
        "financial",
        "bank statements, tax documents, payslips, investments",
    ),
    ("other", "none of the above"),
];

/// `decide(DOC_CATEGORY_SITE, …)` then `choiceOf(…, 'category')`: the
/// decision model's label, `None` when it is unbound, unsure or blocked.
async fn decided_category(
    state: &AppState,
    text: &str,
    filename: &str,
    carries: &Content,
) -> Option<String> {
    let host = InstallHost::load(state).await.ok()?;
    let criteria: Map<String, Value> = CATEGORY_CRITERIA
        .iter()
        .map(|(k, v)| ((*k).to_owned(), Value::from(*v)))
        .collect();
    let mut questions = Map::new();
    questions.insert(
        "category".into(),
        json!({ "type": "choice", "instructions": "Which kind of document is this?", "criteria": criteria }),
    );
    let answers = host
        .decide(
            crate::install_host::decision::DOC_CATEGORY,
            carries,
            json!({ "filename": filename, "content": head(text, 20_000) }),
            questions,
        )
        .await?;
    let label = answers.get("category").filter(|a| a["type"] == "choice")?["choice"].as_str()?;
    CATEGORIES.contains(&label).then(|| label.to_owned())
}

/// `categorize`: the live decision site first (`preferDecision`), else the
/// LLM classifier.
async fn categorize(
    state: &Arc<AppState>,
    row: Option<&ModelConfigRow>,
    text: &str,
    filename: &str,
    user: &str,
    carries: &Content,
) -> String {
    if let Some(category) = decided_category(state, text, filename, carries).await {
        return category;
    }
    let Some(row) = row else {
        tracing::warn!(
            "Categorization failed, defaulting to \"other\": no model may read this document"
        );
        return "other".into();
    };
    let system = format!(
        "You are a document classifier. Classify the document into exactly one of these categories: {}. Respond with ONLY the category name, nothing else.",
        CATEGORIES.join(", ")
    );
    match complete(
        state,
        row,
        &system,
        format!("Filename: {filename}\n\nContent:\n{}", head(text, 3000)),
        0.1,
        20,
        user,
        carries,
    )
    .await
    {
        Ok(a) => category_of(&a).into(),
        Err(err) => {
            tracing::warn!(%err, "Categorization failed, defaulting to \"other\"");
            "other".into()
        }
    }
}

async fn summarize(
    state: &Arc<AppState>,
    row: Option<&ModelConfigRow>,
    text: &str,
    filename: &str,
    user: &str,
    carries: &Content,
) -> String {
    let Some(row) = row else {
        return String::new();
    };
    match complete(
        state,
        row,
        "You are a document summarizer. Provide a concise 2-4 sentence summary of the document content. Focus on the key information, purpose, and any important details.",
        format!("Filename: {filename}\n\nContent:\n{}", head(text, 6000)),
        0.3,
        200,
        user,
        carries,
    )
    .await
    {
        Ok(s) => s.trim().to_owned(),
        Err(err) => {
            tracing::warn!(%err, "Summarization failed");
            String::new()
        }
    }
}

/// `indexDocument`: into the owner's knowledge base, or recorded for catch-up.
async fn index(
    db: &PgPool,
    doc: &Doc,
    id: &str,
    text: &str,
    (purpose, metadata): (&str, &Map<String, Value>),
    carries: &Content,
) -> Result<(), Failed> {
    if !crate::pipeline::workspace::is_uuid(&doc.user_id) {
        return Err(format!("Document {id} is owned by \"{}\", not a user — cannot index it into a personal knowledge base", doc.user_id).into());
    }
    let owner = octipus_rag::KnowledgeOwner::User {
        owner_user_id: doc.user_id.clone(),
        workspace_id: doc.workspace_id.clone(),
    };
    let source = format!("doc:{id}");
    let e = |e: sqlx::Error| Failed::from(e.to_string());
    let on = crate::routes::knowledge::embedding_on(db)
        .await
        .map_err(e)?;
    let refuse = |why: String| async move {
        let whose = (doc.user_id.as_str(), doc.workspace_id.as_deref());
        crate::note_embed::document_later(db, id, whose, purpose, metadata, Some(&why))
            .await
            .map_err(e)
    };
    if on && let Some(why) = crate::note_embed::refused(carries).await {
        let path = Some(doc.original_name.as_str());
        crate::note_embed::forget_outdated(db, &owner, purpose, &source, text, path)
            .await
            .map_err(|e| Failed::from(e.to_string()))?;
        return refuse(why).await;
    }
    octipus_rag::delete_by_source(db, &owner, purpose, &source)
        .await
        .map_err(|e| Failed::from(e.to_string()))?;
    if !on {
        // It is recorded for the catch-up already.
        tracing::info!(
            document_id = id,
            "Document not indexed: no embedding model configured (recorded for catch-up)"
        );
        return Ok(());
    }
    let indexed = crate::note_embed::index_source(
        db,
        &owner,
        purpose,
        &source,
        text,
        metadata,
        Some(id),
        carries.clone(),
    )
    .await;
    let Err(err) = indexed else {
        return sqlx::query("DELETE FROM index_backlog WHERE kind = 'document' AND source_id = $1")
            .bind(id)
            .execute(db)
            .await
            .map(drop)
            .map_err(e);
    };
    // Its level can have risen since it was checked.
    if let Some(why) = crate::note_embed::refused(carries).await {
        return refuse(why).await;
    }
    tracing::error!(%err, document_id = id, "Knowledge indexing failed — document will be marked as failed");
    Err(Failed::from(err))
}

/// `moveToCategory`: `<dir of uncategorized>/<category>/<file>`, or the
/// old path when the move fails.
async fn move_to_category(current: &FsPath, category: &str) -> PathBuf {
    let Some(base) = current.parent().and_then(FsPath::parent) else {
        return current.to_path_buf();
    };
    let dir = base.join(category);
    let Some(name) = current.file_name() else {
        return current.to_path_buf();
    };
    let target = dir.join(name);
    let _ = tokio::fs::create_dir_all(&dir).await;
    if tokio::fs::rename(current, &target).await.is_ok() {
        target
    } else {
        tracing::warn!(current = %current.display(), target = %target.display(), "Failed to move file to category folder");
        current.to_path_buf()
    }
}

#[cfg(test)]
#[path = "documents_worker_pg.rs"]
mod pg_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            for (name, body) in files {
                z.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                z.write_all(body.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        }
        buf.into_inner()
    }

    pub(crate) fn finance_workbook(actuals_readable: bool) -> Vec<u8> {
        finance_workbook_with_actuals(actuals_readable.then_some("<f>SUM(C1:C4)</f><v>12000</v>"))
    }

    fn finance_workbook_with_actuals(marketing_cell: Option<&str>) -> Vec<u8> {
        let worksheet = |marketing_cell, travel| {
            format!(
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
                <row r="3"><c r="B3" t="inlineStr"><is><t>Category</t></is></c><c r="C3" t="inlineStr"><is><t>EUR</t></is></c></row>
                <row r="5"><c r="B5" t="inlineStr"><is><t>Marketing</t></is></c><c r="C5">{marketing_cell}</c></row>
                <row r="9"><c r="B9" t="inlineStr"><is><t>Travel</t></is></c><c r="C9"><v>{travel}</v></c></row>
                </sheetData></worksheet>"#
            )
        };
        let budget = worksheet("<v>10000</v>", 5_000);
        let actuals = marketing_cell.map(|cell| worksheet(cell, 4_500));
        let mut files = vec![
            (
                "[Content_Types].xml",
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#,
            ),
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                <Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
                </Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets>
              <sheet name="Budget" sheetId="1" r:id="r1"/><sheet name="Actuals" sheetId="2" r:id="r2"/>
              <sheet name="Empty" sheetId="3" r:id="r3" state="hidden"/><sheet name="Chart" sheetId="4" r:id="r4"/>
              </sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
              <Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
              <Relationship Id="r2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
              <Relationship Id="r3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.xml"/>
              <Relationship Id="r4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chartsheet" Target="chartsheets/sheet1.xml"/>
              </Relationships>"#,
            ),
            ("xl/worksheets/sheet1.xml", budget.as_str()),
            (
                "xl/worksheets/sheet3.xml",
                "<worksheet><sheetData/></worksheet>",
            ),
            ("xl/chartsheets/sheet1.xml", "<chartsheet/>"),
        ];
        if let Some(actuals) = actuals.as_deref() {
            files.push(("xl/worksheets/sheet2.xml", actuals));
        }
        zip_of(&files)
    }

    #[test]
    fn an_uncalculated_formula_makes_a_mixed_workbook_incomplete() {
        for formula in [
            "<f>SUM(C1:C4)</f>",
            "<f>SUM(C1:C4)</f><v/>",
            r#"<f t="shared" si="0"/>"#,
        ] {
            let bytes = finance_workbook_with_actuals(Some(formula));
            let error = sheet_text(bytes, "Finance.xlsx").unwrap_err();
            assert!(error.contains("is incomplete"), "{error}");
            assert!(
                error.contains("\"Actuals\" (Formula at C5 has no cached result"),
                "{error}"
            );
        }
    }

    #[test]
    fn wide_sheet_chunks_keep_the_address_of_every_value() {
        use calamine::Data;
        use octipus_tools::data::sheets::{Rows, column_letters};

        let rows: Rows = (0..35)
            .map(|row| {
                let cells = (0..12)
                    .map(|col| {
                        let value = if row == 0 {
                            "Duplicate Category".to_owned()
                        } else {
                            format!("value-{row}-{col}")
                        };
                        (col, Data::String(value))
                    })
                    .collect();
                (row, cells)
            })
            .collect();
        let table = sheet_table(rows).unwrap();
        let chunks = octipus_rag::chunk_markdown(&format!(
            "# Workbook: \"Finance.xlsx\"\n\n## Sheet: \"Wide\"\n\n{table}"
        ));
        assert!(chunks.len() > 2);
        let lines: std::collections::HashSet<_> = chunks
            .iter()
            .flat_map(|chunk| {
                assert_eq!(
                    chunk.section_path,
                    ["Workbook: \"Finance.xlsx\"", "Sheet: \"Wide\""]
                );
                chunk.content.lines()
            })
            .collect();
        for row in 1..35 {
            for col in 0..12 {
                let address = format!("{}{}", column_letters(col), row + 1);
                assert!(lines.contains(format!("{address}: value-{row}-{col}").as_str()));
            }
        }
    }

    #[test]
    fn spreadsheet_text_preserves_source_coordinates_and_tab_coverage() {
        let text = sheet_text(finance_workbook(true), "Finance.xlsx").unwrap();
        assert!(
            text.contains("## Sheet: \"Empty\"\n\nNo populated rows."),
            "{text}"
        );
        assert!(
            text.contains("## Sheet: \"Chart\"\n\nNon-worksheet tab."),
            "{text}"
        );
        let chunks = octipus_rag::chunk_markdown(&text);
        for (sheet, marketing, travel) in [("Budget", 10_000, 5_000), ("Actuals", 12_000, 4_500)] {
            let heading = format!("Sheet: \"{sheet}\"");
            let chunk = chunks
                .iter()
                .find(|c| c.section_path.contains(&heading))
                .unwrap();
            assert_eq!(chunk.section_path, ["Workbook: \"Finance.xlsx\"", &heading]);
            assert!(
                chunk
                    .content
                    .contains("| Source row (header row 3) | Category [B] | EUR [C] |")
            );
            assert!(
                chunk
                    .content
                    .contains(&format!("| 5 | Marketing | {marketing} |"))
            );
            assert!(
                chunk
                    .content
                    .contains(&format!("| 9 | Travel | {travel} |"))
            );
        }
    }

    #[test]
    fn office_parts_expand_within_bounds() {
        // A part that inflates past the per-part cap fails the document.
        let bomb = format!("<w:document>{}</w:document>", " ".repeat((32 << 20) + 1));
        let err = docx_text(&zip_of(&[("word/document.xml", &bomb)])).unwrap_err();
        assert!(err.contains("extraction limit"), "{err}");
        // The total budget is shared by every part one document reads.
        let bytes = zip_of(&[("a.xml", "0123456789"), ("b.xml", "0123456789")]);
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.as_slice())).unwrap();
        let mut budget = 15;
        assert_eq!(
            zip_entry(&mut zip, "a.xml", &mut budget)
                .unwrap()
                .as_deref(),
            Some("0123456789")
        );
        assert_eq!(budget, 5);
        assert!(zip_entry(&mut zip, "b.xml", &mut budget).is_err());
        assert_eq!(zip_entry(&mut zip, "missing.xml", &mut budget), Ok(None));
    }

    #[tokio::test]
    async fn legacy_doc_reads_body_footnotes_and_endnotes_like_word_extractor() {
        // Fixture: tests/fixtures/r1_review_legacy.fodt saved as "MS Word 97" by
        // LibreOffice; the expected text is word-extractor 1.0's, as
        // `extractDocLegacy` joins it (recorded once with node).
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let expected: String = serde_json::from_str(
            &std::fs::read_to_string(fixtures.join("r1_review_legacy.doc.json")).unwrap(),
        )
        .unwrap();
        let path = fixtures.join("r1_review_legacy.doc");
        let text = extract_structured(&path, "r1_review_legacy.doc", "application/msword")
            .await
            .map_err(|f| f.message)
            .unwrap();
        assert_eq!(text, expected);
        assert!(text.contains("Footnote: audited") && text.contains("Endnote: covenant"));
        // Not an OLE file, and an OLE file too short to say anything.
        assert!(legacy_doc::doc_text(b"plain text", "x.doc").is_err());
    }

    #[test]
    fn classify_follows_node() {
        assert_eq!(classify("image/png", "a.png"), Strategy::Ocr);
        assert_eq!(classify("application/pdf", "a.pdf"), Strategy::Ocr);
        assert_eq!(
            classify("application/octet-stream", "A.DOCX"),
            Strategy::Structured
        );
        assert_eq!(classify("text/plain", "a.md"), Strategy::Text);
        assert_eq!(classify("", ".bashrc"), Strategy::Text);
        assert_eq!(ext_of("/x/y.tar.GZ"), ".gz");
    }

    #[test]
    fn ocr_cleanup_and_substance() {
        assert_eq!(
            clean_ocr("<|ref|>x<|/ref|>a\n\n\n\nb <|det|>[1]<|/det|>"),
            "a\n\nb"
        );
        assert!(!is_substantive("short"));
        let long = "word ".repeat(20);
        assert!(is_substantive(&long));
        assert!(!is_substantive(&"1234 ".repeat(30)));
        assert_eq!(category_of(" Invoices\n"), "invoices");
        assert_eq!(category_of("It is a receipts doc"), "receipts");
        assert_eq!(category_of("??"), "other");
    }

    #[test]
    fn docx_and_pptx_text() {
        let doc = r#"<w:document><w:body>
            <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Title &amp; more</w:t></w:r></w:p>
            <w:p><w:r><w:t xml:space="preserve">Hello </w:t></w:r><w:r><w:t>world</w:t></w:r></w:p>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/></w:numPr></w:pPr><w:r><w:t>item</w:t></w:r></w:p>
            <w:p/></w:body></w:document>"#;
        let bytes = zip_of(&[("word/document.xml", doc)]);
        assert_eq!(
            docx_text(&bytes).unwrap(),
            "## Title & more\n\nHello world\n\n- item"
        );

        let slide = |t: &str| {
            format!(
                "<p:sld><a:p><a:r><a:t>{t}</a:t></a:r></a:p><a:p><a:r><a:t>2nd</a:t></a:r></a:p></p:sld>"
            )
        };
        let (s1, s2) = (slide("One"), slide("Two"));
        let note = "<p:notes><a:p><a:r><a:t>Say hi</a:t></a:r></a:p><a:p><a:r><a:t>1</a:t></a:r></a:p></p:notes>";
        let bytes = zip_of(&[
            ("ppt/slides/slide2.xml", &s2),
            ("ppt/slides/slide1.xml", &s1),
            ("ppt/notesSlides/notesSlide1.xml", note),
        ]);
        assert_eq!(
            pptx_text(&bytes).unwrap(),
            "## Slide 1\n\nOne\n\n2nd\n\n**Notes:** Say hi\n\n## Slide 2\n\nTwo\n\n2nd\n"
        );
    }

    #[test]
    fn cells_render_like_node() {
        use calamine::Data;
        assert_eq!(render_cell(&Data::Float(1.0)), "1");
        assert_eq!(render_cell(&Data::Float(1.5)), "1.5");
        assert_eq!(render_cell(&Data::String("a|b\nc\\".into())), "a\\|b c\\\\");
        assert_eq!(render_cell(&Data::Empty), "");
    }

    #[tokio::test]
    async fn files_move_into_the_category_folder() {
        let root = std::env::temp_dir().join(format!("docw-{}", uuid::Uuid::new_v4()));
        let up = root.join("uncategorized");
        std::fs::create_dir_all(&up).unwrap();
        let f = up.join("a.txt");
        std::fs::write(&f, "x").unwrap();
        let moved = move_to_category(&f, "reports").await;
        assert_eq!(moved, root.join("reports").join("a.txt"));
        assert!(moved.exists());
        let missing = move_to_category(&up.join("gone.txt"), "reports").await;
        assert_eq!(missing, up.join("gone.txt"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
