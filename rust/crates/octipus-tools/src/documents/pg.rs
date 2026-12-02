//! [`PgDocuments`]: the [`DocumentsHost`] over Postgres for a personal turn.
//!
//! Native here: the personal document repository
//! (`scopedRepos(agentPrincipal(context)).documents`: owner plus the personal
//! workspace rule, newest first), the session protection level
//! (src/core/protection/session-level.ts: raised in memory, written through
//! to `sessions.protection_level`), `readKnowledge`'s level lookup
//! (`documentRepository.protectionLevelsSystem`) and `saveExportedDocument`
//! (src/core/documents/export-store.ts: the file under the documents root,
//! a `completed` row in `Exports`).
//!
//! Injected until the documents subsystem goes native (item 4c `1e540ced`):
//! the knowledge search (`hybridSearch`, which needs the embedding service)
//! and the docx/xlsx renderers. A space turn's repository
//! (`SpaceDocumentRepo`, the member's role) is not here either: a space turn
//! is refused rather than read in the personal scope.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::task::JoinHandle;

use super::{Document, DocumentsHost, ExportOutcome, ExportRequest, KnowledgeHit};
use crate::ToolContext;

/// What a repository failure answers. Node's answer carries Drizzle's
/// `Failed query: <sql>` (known issue #10); Rust gives no SQL.
const QUERY_FAILED: &str = "Document query failed.";
const NOT_IN_SPACE: &str = "Space documents are not available to this tool yet";
const EXPORT_CATEGORY: &str = "Exports";
const DOCX_MIME: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// The personal scope of `scopedRepos` (`owner` + `workspaceFilter`): the
/// user's rows, in the agent's workspace or none, never in a shared one.
const SCOPE: &str = "user_id = $1
    AND ($2::uuid IS NULL OR workspace_id = $2::uuid OR workspace_id IS NULL)
    AND (workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = workspace_id AND pw.kind = 'personal'))";

const COLUMNS: &str = r#"id::text, original_name, protection_level::int8, mime_type, size::int8, category,
    status::text, summary, ocr_text, storage_path,
    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    to_char(processed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    metadata::text"#;

type Row = (
    String,
    String,
    Option<i64>,
    String,
    i64,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
);

/// `hybridSearch(agentKnowledgeScope(context), query, limit, 'document')`.
pub type Search =
    Box<dyn Fn(&ToolContext, &str, f64) -> Result<Vec<KnowledgeHit>, String> + Send + Sync>;

/// A renderer's failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// `DocumentExportError`: answered as `{ error }`.
    Refused(String),
    /// Anything else: the call fails with this message.
    Failed(String),
}

/// `markdownToDocx(markdown, { title })` or `sheetsToXlsx(markdownToSheets(markdown))`.
pub type Render = Box<dyn Fn(&ExportRequest) -> Result<Vec<u8>, RenderError> + Send + Sync>;

/// Session id → (level, last-use tick).
type Levels = HashMap<String, (i64, u64)>;

/// session-level.ts `MAX_SESSIONS`.
const MAX_SESSIONS: usize = 2_000;

pub struct PgDocuments {
    db: PgPool,
    /// `config.workspace.documentsPath`, resolved.
    documents_root: PathBuf,
    /// `isModuleOn('protection')`: the level reaches the agent only then.
    protection_on: bool,
    search: Search,
    render: Render,
    /// Session id → (level read, last use) (session-level.ts `levels`),
    /// bounded to [`MAX_SESSIONS`] least recently used like Node.
    // ponytail: O(n) scan on eviction, fine at 2,000; an LRU crate if the bound grows.
    levels: Mutex<(u64, Levels)>,
    /// Pending write-throughs, awaited by [`PgDocuments::settle`].
    writes: Mutex<Vec<JoinHandle<()>>>,
}

impl PgDocuments {
    #[must_use]
    pub fn new(
        db: PgPool,
        documents_root: PathBuf,
        protection_on: bool,
        search: Search,
        render: Render,
    ) -> Self {
        Self {
            db,
            documents_root,
            protection_on,
            search,
            render,
            levels: Mutex::default(),
            writes: Mutex::default(),
        }
    }

    /// Waits for the level writes started so far (Node's background
    /// `raiseProtectionLevel` chain).
    pub async fn settle(&self) {
        let pending = std::mem::take(
            &mut *self
                .writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for write in pending {
            let _ = write.await;
        }
    }

    /// `raiseSessionLevel`: never lowers; 1 until something leveled is read;
    /// only uuid session ids are written through.
    fn raise(&self, session_id: &str, level: Option<i64>) {
        if session_id.is_empty() {
            return;
        }
        let next = effective(level);
        {
            let mut guard = self
                .levels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (tick, levels) = &mut *guard;
            *tick += 1;
            let known = levels.get_mut(session_id).map(|entry| {
                entry.1 = *tick; // a session in use stays in the cache
                entry.0
            });
            if next <= known.unwrap_or(1) {
                return;
            }
            levels.insert(session_id.to_owned(), (next, *tick));
            if levels.len() > MAX_SESSIONS {
                // An evicted session is written through again: `greatest` keeps the row right.
                if let Some(oldest) = levels
                    .iter()
                    .min_by_key(|(_, (_, used))| *used)
                    .map(|(id, _)| id.clone())
                {
                    levels.remove(&oldest);
                }
            }
        }
        if !is_uuid(session_id) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::error!(
                session_id,
                "protection level: no runtime to persist the session level"
            );
            return;
        };
        let (db, id) = (self.db.clone(), session_id.to_owned());
        let write = rt.spawn(async move {
            let done = sqlx::query(
                "UPDATE sessions SET protection_level = greatest(coalesce(protection_level, 0), $2::int2)
                 WHERE id = $1::uuid",
            )
            .bind(&id)
            .bind(next)
            .execute(&db)
            .await;
            if let Err(err) = done {
                tracing::error!(%err, session_id = id, "protection level: persisting the session level failed");
            }
        });
        let mut writes = self
            .writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writes.retain(|w| !w.is_finished());
        writes.push(write);
    }

    async fn rows(
        &self,
        ctx: &ToolContext,
        filter: &str,
        param: Option<&str>,
        order: bool,
        limit: Option<i64>,
    ) -> Result<Vec<Document>, String> {
        if ctx.in_space {
            return Err(NOT_IN_SPACE.into());
        }
        let mut sql = format!("SELECT {COLUMNS} FROM documents WHERE {SCOPE}{filter}");
        if order {
            // `LIMIT NULL` is no limit.
            sql.push_str(" ORDER BY created_at DESC LIMIT $4");
        }
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&ctx.user_id)
            .bind(ctx.workspace_id.as_deref())
            .bind(param)
            .bind(limit)
            .fetch_all(&self.db)
            .await
            .map_err(|err| {
                tracing::warn!(%err, "documents: query failed");
                QUERY_FAILED.to_owned()
            })?;
        rows.into_iter().map(document).collect()
    }
}

/// `effectiveProtectionLevel`: 1–4, anything else is unclear (4).
fn effective(level: Option<i64>) -> i64 {
    level.filter(|l| (1..=4).contains(l)).unwrap_or(4)
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}

fn document(r: Row) -> Result<Document, String> {
    let metadata = match r.12 {
        Some(text) => serde_json::from_str(&text).map_err(|e| e.to_string())?,
        None => Value::Null,
    };
    Ok(Document {
        id: r.0,
        original_name: r.1,
        protection_level: r.2,
        mime_type: r.3,
        size: r.4,
        category: r.5,
        status: r.6,
        summary: r.7,
        ocr_text: r.8,
        storage_path: r.9,
        created_at: r.10,
        processed_at: r.11,
        metadata,
    })
}

/// `exportFilename`: control characters and `<>:"/\|?*` become spaces,
/// whitespace runs one space, trimmed, at most 120 UTF-16 units.
fn export_filename(title: &str, extension: &str) -> String {
    let mut base = String::new();
    let mut gap = false;
    for c in js::trim(title).chars() {
        if c < ' ' || "<>:\"/\\|?*".contains(c) || js::js_space(c) {
            if !gap {
                base.push(' ');
            }
            gap = true;
        } else {
            base.push(c);
            gap = false;
        }
    }
    let units: Vec<u16> = js::trim(&base).encode_utf16().take(120).collect();
    let base = String::from_utf16_lossy(&units);
    format!(
        "{}.{extension}",
        if base.is_empty() { "export" } else { &base }
    )
}

impl DocumentsHost for PgDocuments {
    async fn list(
        &self,
        ctx: &ToolContext,
        category: Option<&str>,
        limit: Option<f64>,
    ) -> Result<Vec<Document>, String> {
        // Drizzle binds the number as is; Postgres refuses a fraction.
        #[allow(clippy::cast_possible_truncation, clippy::float_cmp)]
        let limit = match limit {
            None => None,
            Some(n) if n.fract() == 0.0 && n < 9.2e18 => Some(n as i64),
            Some(_) => return Err(QUERY_FAILED.to_owned()),
        };
        let filter = if category.is_some() {
            " AND category = $3"
        } else {
            " AND $3::text IS NULL"
        };
        self.rows(ctx, filter, category, true, limit).await
    }

    async fn find(&self, ctx: &ToolContext, id: &str) -> Result<Option<Document>, String> {
        if !is_uuid(id) {
            return Ok(None);
        }
        let mut found = self
            .rows(
                ctx,
                " AND id = $3::uuid AND $4::int8 IS NULL",
                Some(id),
                false,
                None,
            )
            .await?;
        Ok(found.pop())
    }

    async fn search(
        &self,
        ctx: &ToolContext,
        query: &str,
        limit: f64,
    ) -> Result<Vec<KnowledgeHit>, String> {
        (self.search)(ctx, query, limit)
    }

    fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64> {
        self.raise(session_id, level);
        self.protection_on.then(|| effective(level))
    }

    async fn read_knowledge(&self, session_id: &str, source_ids: &[Option<String>]) {
        if session_id.is_empty() {
            return;
        }
        let mut ids: Vec<&str> = Vec::new();
        for id in source_ids.iter().flatten() {
            if let Some(id) = id.strip_prefix("doc:")
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return;
        }
        let uuids: Vec<&str> = ids.iter().copied().filter(|id| is_uuid(id)).collect();
        let stored: Result<HashMap<String, Option<i64>>, sqlx::Error> = if uuids.is_empty() {
            Ok(HashMap::new())
        } else {
            sqlx::query_as::<_, (String, Option<i64>)>(
                "SELECT id::text, protection_level::int8 FROM documents WHERE id = ANY($1::text[]::uuid[])",
            )
            .bind(&uuids)
            .fetch_all(&self.db)
            .await
            .map(|rows| rows.into_iter().collect())
        };
        match stored {
            Ok(stored) => {
                let level = ids
                    .iter()
                    .map(|id| effective(stored.get(*id).copied().flatten()))
                    .max();
                self.raise(session_id, level);
            }
            Err(err) => {
                // Levels that cannot be read count as unclear: the hits were handed over.
                tracing::warn!(%err, session_id, "protection level: document levels unreadable");
                self.raise(session_id, None);
            }
        }
    }

    async fn export(
        &self,
        ctx: &ToolContext,
        request: ExportRequest,
    ) -> Result<ExportOutcome, String> {
        if ctx.in_space {
            return Err(NOT_IN_SPACE.into());
        }
        let content = match (self.render)(&request) {
            Ok(content) => content,
            Err(RenderError::Refused(message)) => return Ok(ExportOutcome::Refused(message)),
            Err(RenderError::Failed(message)) => return Err(message),
        };
        let extension = request.format.as_str();
        let dir = self
            .documents_root
            .join("users")
            .join(&ctx.user_id)
            .join("workspaces")
            .join(ctx.workspace_id.as_deref().unwrap_or("default"))
            .join(EXPORT_CATEGORY.to_lowercase());
        let stored = format!("{}.{extension}", uuid::Uuid::new_v4());
        let path = dir.join(&stored);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::write(&path, &content)
            .await
            .map_err(|e| e.to_string())?;

        let original_name = export_filename(&request.save_title, extension);
        let mime = if extension == "docx" {
            DOCX_MIME
        } else {
            XLSX_MIME
        };
        let size = i64::try_from(content.len()).map_err(|e| e.to_string())?;
        let id: String = sqlx::query_scalar(
            "INSERT INTO documents (filename, original_name, mime_type, size, category, ocr_text, summary,
                status, storage_path, processed_at, metadata, user_id, workspace_id)
             VALUES ($1, $2, $3, $4, $5, NULL, $6, 'completed', $7, date_trunc('milliseconds', now()),
                $8::jsonb, $9, $10::uuid)
             RETURNING id::text",
        )
        .bind(&stored)
        .bind(&original_name)
        .bind(mime)
        .bind(size)
        .bind(EXPORT_CATEGORY)
        .bind(request.summary.as_deref())
        .bind(path.to_string_lossy().as_ref())
        .bind(json!({ "source": "export", "title": request.save_title }).to_string())
        .bind(&ctx.user_id)
        .bind(ctx.workspace_id.as_deref())
        .fetch_one(&self.db)
        .await
        .map_err(|err| {
            tracing::warn!(%err, "documents: export insert failed");
            QUERY_FAILED.to_owned()
        })?;

        let mut saved = Map::new();
        saved.insert("documentId".into(), id.clone().into());
        saved.insert("filename".into(), original_name.into());
        saved.insert("mimeType".into(), mime.into());
        saved.insert("size".into(), size.into());
        saved.insert(
            "downloadUrl".into(),
            format!("/api/documents/{id}/raw?download=1").into(),
        );
        Ok(ExportOutcome::Saved(saved))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_filename_matches_node() {
        assert_eq!(export_filename("  Q3 report  ", "docx"), "Q3 report.docx");
        assert_eq!(export_filename("a<>:\"/\\|?*b\t\n c", "xlsx"), "a b c.xlsx");
        assert_eq!(export_filename(" ?* ", "docx"), "export.docx");
        assert_eq!(export_filename("\u{0}x\u{1f}", "docx"), "x.docx");
        let long = "é".repeat(130);
        assert_eq!(
            export_filename(&long, "docx"),
            format!("{}.docx", "é".repeat(120))
        );
    }

    #[test]
    fn effective_levels() {
        assert_eq!(effective(Some(2)), 2);
        assert_eq!(effective(Some(0)), 4);
        assert_eq!(effective(Some(5)), 4);
        assert_eq!(effective(None), 4);
    }

    #[tokio::test]
    async fn finished_level_writes_are_reaped_and_failed_writes_settle() {
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        // A closed pool fails immediately, without a network or timeout dependency.
        db.close().await;
        let docs = PgDocuments::new(
            db,
            PathBuf::new(),
            true,
            Box::new(|_, _, _| Ok(Vec::new())),
            Box::new(|_| Ok(Vec::new())),
        );
        let mut finished = tokio::spawn(async {});
        (&mut finished).await.unwrap();
        docs.writes.lock().unwrap().push(finished);

        let session = "55555555-5555-4555-8555-555555555551";
        docs.raise(session, Some(3));
        assert_eq!(docs.writes.lock().unwrap().len(), 1);
        docs.settle().await;
        assert!(docs.writes.lock().unwrap().is_empty());

        // A lower read must neither enqueue another write nor prevent repeated settlement.
        docs.raise(session, Some(2));
        assert!(docs.writes.lock().unwrap().is_empty());
        docs.settle().await;
    }

    #[tokio::test]
    async fn level_cache_keeps_the_most_recent_sessions() {
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let docs = PgDocuments::new(
            db,
            PathBuf::new(),
            true,
            Box::new(|_, _, _| Ok(Vec::new())),
            Box::new(|_| Ok(Vec::new())),
        );
        docs.raise("s-0", Some(2));
        for i in 1..=MAX_SESSIONS {
            docs.raise(&format!("s-{i}"), Some(2));
            docs.raise("s-0", Some(2)); // in use: stays cached
        }
        let (_, levels) = &*docs.levels.lock().unwrap();
        assert_eq!(levels.len(), MAX_SESSIONS);
        assert!(levels.contains_key("s-0"));
        assert!(!levels.contains_key("s-1"));
        assert!(levels.contains_key(&format!("s-{MAX_SESSIONS}")));
    }
}
