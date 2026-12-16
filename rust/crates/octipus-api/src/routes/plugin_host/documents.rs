//! `documents:read` / `documents:write` of src/api/routes/plugin-host.ts and
//! src/plugins/packages/host-documents.ts: `contentRepos(principal).documents`
//! (`ScopedDocumentRepo`, `SpaceDocumentRepo`) as SQL, the file under the
//! workspace's documents directory, and the knowledge index (fail-soft).

use std::path::{Path as FsPath, PathBuf};

use axum::body::Bytes;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::authz::{Authorized, Host, Out, run};
use super::tasks::{body_of, invalid, space_refusal};
use super::validate as v;
use super::{effective_level, is_uuid, note_host_read, raise_session_level};
use crate::pipeline::{Failure, Workspace};
use crate::routes::spaces::{Membership, Refusal, require_can};

/// The row as the endpoints read it.
const COLUMNS: &str = r#"json_build_object('id', d.id, 'originalName', d.original_name, 'mimeType', d.mime_type,
    'size', d.size, 'category', d.category, 'summary', d.summary, 'ocrText', d.ocr_text,
    'protectionLevel', d.protection_level, 'storagePath', d.storage_path, 'metadata', d.metadata,
    'createdAt', to_char(d.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// `scope.shared(documents)`: `$1` user, `$2` workspace. Personally the
/// user's rows in the workspace or none, never a space's; in a space its
/// rows (a guest none).
fn shared(a: &Authorized) -> &'static str {
    match &a.principal.workspace {
        Workspace::Shared { role, .. } if role == "guest" => "d.workspace_id = $2::uuid AND FALSE",
        Workspace::Shared { .. } => "d.workspace_id = $2::uuid AND $1::text IS NOT NULL",
        Workspace::Personal { .. } => {
            "d.user_id = $1
             AND ($2::uuid IS NULL OR d.workspace_id = $2::uuid OR d.workspace_id IS NULL)
             AND (d.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = d.workspace_id AND pw.kind = 'personal'))"
        }
    }
}

/// `findInScope(id)`.
async fn find_in_scope(a: &Authorized, id: &str) -> Result<Option<Value>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let row: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM documents d WHERE d.id = $3::uuid AND {} LIMIT 1",
        shared(a)
    )))
    .bind(&a.principal.user_id)
    .bind(a.principal.workspace_id())
    .bind(id)
    .fetch_optional(&a.db)
    .await?;
    row.map(|r| serde_json::from_str(&r).map_err(|e| Failure::internal(e.to_string())))
        .transpose()
}

/// `repos.can('write'); repos.assertOpen()`: a `SpaceError` in a space, nothing personally.
fn can_write(a: &Authorized) -> Option<Out> {
    let Workspace::Shared { role, archived, .. } = &a.principal.workspace else {
        return None;
    };
    if *archived {
        return Some(space_refusal("archived", "This space is archived".into()));
    }
    let can = require_can(
        Some(Membership {
            role: role.clone(),
            scope: None,
            remote: None,
        }),
        "write",
    );
    match can {
        Err(Refusal::Space(code, message)) => Some(space_refusal(code, message)),
        _ => None,
    }
}

fn level_of(doc: &Value) -> u8 {
    doc.get("protectionLevel")
        .and_then(Value::as_i64)
        .map_or(4, |l| effective_level(i32::try_from(l).unwrap_or(0)))
}

fn protection_refusal(level: u8, max: u8) -> Out {
    Out::refuse(
        StatusCode::FORBIDDEN,
        format!("The document is at protection level {level}; this package may see up to {max}"),
        "protection_level",
    )
}

fn not_found() -> Out {
    Out::refuse(StatusCode::NOT_FOUND, "Document not found", "not_found")
}

/// `GET /plugin-host/documents/:id`.
pub(crate) async fn documents_read(h: Host, Path(id): Path<String>) -> Response {
    if !v::id(&id, 0, 64) {
        return invalid();
    }
    run(&h, "documents.read", Some("documents:read"), false, |a| async move {
        let Some(doc) = find_in_scope(&a, &id).await? else {
            // Node sets no audit code here.
            return Ok(super::tasks::answer(
                StatusCode::NOT_FOUND,
                json!({ "error": "Document not found", "code": "not_found" }),
            ));
        };
        let level = level_of(&doc);
        if level > a.grant.max_protection {
            let out = protection_refusal(level, a.grant.max_protection);
            return Ok(super::tasks::answer(out.status.unwrap_or(StatusCode::FORBIDDEN), out.body));
        }
        raise_session_level(&a.db, a.grant.session_id.as_deref(), level).await;
        note_host_read(&a.db, &a.grant, level).await?;
        Ok(Out::ok(json!({
            "id": doc.get("id"), "name": doc.get("originalName"), "mimeType": doc.get("mimeType"),
            "size": doc.get("size"), "category": doc.get("category"), "summary": doc.get("summary"),
            "text": doc.get("ocrText"), "protectionLevel": level, "createdAt": doc.get("createdAt"),
        })))
    })
    .await
}

/// `documentName`: no path characters, one extension of the type.
fn document_name(raw: &str, mime: &str) -> String {
    let ext = extension_of(mime);
    let mut cleaned = String::with_capacity(raw.len());
    let mut in_bad = false;
    for c in raw.chars() {
        let bad = c <= '\u{1f}' || "<>:\"/\\|?*".contains(c);
        if bad {
            if !in_bad {
                cleaned.push(' ');
            }
            in_bad = true;
        } else {
            cleaned.push(c);
            in_bad = false;
        }
    }
    // `\s+` → ' ', then `trim()` (JavaScript whitespace).
    let collapsed = cleaned
        .split(js_space)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let lower = collapsed.to_lowercase();
    let stem = [".markdown", ".md", ".txt"]
        .iter()
        .find(|e| lower.ends_with(*e) && lower.len() == collapsed.len())
        .map_or(collapsed.as_str(), |e| {
            &collapsed[..collapsed.len() - e.len()]
        });
    // `.slice(0, 150)`: UTF-16 units.
    let mut base = String::new();
    let mut units = 0;
    for c in stem.chars() {
        units += c.len_utf16();
        if units > 150 {
            break;
        }
        base.push(c);
    }
    let base = base.trim_end_matches(|c: char| c == '.' || js_space(c));
    format!("{}.{ext}", if base.is_empty() { "document" } else { base })
}

/// JavaScript's `\s`.
fn js_space(c: char) -> bool {
    c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}')
}

fn extension_of(mime: &str) -> &'static str {
    if mime == "text/markdown" { "md" } else { "txt" }
}

/// `content.slice(0, 500)` (UTF-16 units; a cut surrogate pair keeps its high half as U+FFFD).
fn head_500(content: &str) -> String {
    let units: Vec<u16> = content.encode_utf16().take(500).collect();
    String::from_utf16_lossy(&units)
}

/// `config.workspace.documentsPath`, resolved.
async fn documents_root(h: &Host) -> Result<PathBuf, Failure> {
    let native = h
        .state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("documents without a database"))?;
    let configured = native
        .settings()
        .current()
        .await
        .and_then(|s| {
            s.service
                .get("workspace.documentsPath")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "./workspace/documents".into());
    Ok(std::path::absolute(&configured).unwrap_or_else(|_| PathBuf::from(configured)))
}

/// `dirname(uploadDirectory())/plugin-<name>`: beside the workspace's uploads.
fn document_dir(root: &FsPath, a: &Authorized) -> PathBuf {
    let base = match &a.principal.workspace {
        Workspace::Shared { id, .. } => root.join("spaces").join(id),
        Workspace::Personal { id } => root
            .join("users")
            .join(&a.principal.user_id)
            .join("workspaces")
            .join(id),
    };
    base.join(format!("plugin-{}", a.grant.plugin))
}

/// `indexDocument`: fail-soft; without an embedding model the document is
/// recorded for the catch-up (an update's earlier passages removed first).
async fn index_document(
    db: &PgPool,
    a: &Authorized,
    id: &str,
    path: &str,
    text: &str,
    replace: bool,
) {
    let owner = octipus_rag::KnowledgeOwner::User {
        owner_user_id: a.principal.user_id.clone(),
        workspace_id: Some(a.principal.workspace_id().to_owned()),
    };
    let source = format!("doc:{id}");
    let mut metadata = Map::new();
    metadata.insert("filePath".into(), path.into());
    let result: Result<(), String> = async {
        let on = crate::routes::knowledge::embedding_on(db).await.map_err(|e| e.to_string())?;
        if replace {
            octipus_rag::delete_by_source(db, &owner, "document", &source)
                .await
                .map_err(|e| e.to_string())?;
        }
        if on {
            return crate::note_embed::index_source(
                db,
                &owner,
                "document",
                &source,
                text,
                &metadata,
                Some(id),
            )
            .await;
        }
        sqlx::query(
            "INSERT INTO index_backlog (kind, source_id, owner_user_id, workspace_id, purpose, metadata)
             VALUES ('document', $1, $2::uuid, $3::uuid, 'document', $4::jsonb)
             ON CONFLICT (kind, source_id) DO UPDATE SET owner_user_id = EXCLUDED.owner_user_id,
               workspace_id = EXCLUDED.workspace_id, purpose = EXCLUDED.purpose, metadata = EXCLUDED.metadata,
               attempts = 0, last_error = NULL",
        )
        .bind(id)
        .bind(&a.principal.user_id)
        .bind(a.principal.workspace_id())
        .bind(Value::Object(metadata.clone()).to_string())
        .execute(db)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
    .await;
    if let Err(err) = result {
        tracing::warn!(
            document_id = id,
            err,
            "plugin-host: document saved but knowledge indexing failed"
        );
    }
}

/// `writeFileAt`: the file, its directory made first.
async fn write_file(path: &FsPath, content: &str) -> Result<(), Failure> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| Failure::internal(format!("documents: {e}")))?;
    }
    tokio::fs::write(path, content)
        .await
        .map_err(|e| Failure::internal(format!("documents: {e}")))
}

/// `POST /plugin-host/documents` (`createPluginDocument`).
pub(crate) async fn documents_create(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::documents_create) else {
        return invalid();
    };
    let root = documents_root(&h).await;
    run(&h, "documents.create", Some("documents:write"), false, |a| async move {
        if let Some(refused) = can_write(&a) {
            return Ok(refused);
        }
        let text = |k: &str| b.get(k).and_then(Value::as_str);
        let mime = text("mimeType").unwrap_or("text/markdown");
        let content = text("content").unwrap_or_default();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let asked = b.get("protectionLevel").and_then(Value::as_f64).map_or(1, |l| l as u8);
        let level = a.grant.read_level().max(asked);
        let name = document_name(text("name").unwrap_or_default(), mime);
        let dir = document_dir(&root?, &a);
        let stored = format!("{}.{}", uuid::Uuid::new_v4(), extension_of(mime));
        let path = dir.join(&stored);
        write_file(&path, content).await?;
        let size = content.len();
        let path_text = path.to_string_lossy().into_owned();
        let id: String = sqlx::query_scalar(
            "INSERT INTO documents (filename, original_name, mime_type, size, category, ocr_text, summary,
               status, storage_path, processed_at, protection_level, metadata, user_id, workspace_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'completed', $8, date_trunc('milliseconds', clock_timestamp()),
               $9, $10::jsonb, $11, $12::uuid)
             RETURNING id::text",
        )
        .bind(&stored)
        .bind(&name)
        .bind(mime)
        .bind(i64::try_from(size).unwrap_or(i64::MAX))
        .bind(text("category"))
        .bind(content)
        .bind(text("summary").map_or_else(|| head_500(content), str::to_owned))
        .bind(&path_text)
        .bind(i16::from(level))
        .bind(json!({ "source": "plugin", "sourceRef": { "plugin": a.grant.plugin, "tool": a.grant.tool } }).to_string())
        .bind(&a.principal.user_id)
        .bind(a.principal.workspace_id())
        .fetch_one(&a.db)
        .await?;
        {
            let (db, content) = (a.db.clone(), content.to_owned());
            // `void indexDocument(...)`: after the answer.
            let a2 = Authorized { grant: std::sync::Arc::clone(&a.grant), principal: a.principal.clone(), db: a.db.clone() };
            let (id, path_text) = (id.clone(), path_text.clone());
            tokio::spawn(async move { index_document(&db, &a2, &id, &path_text, &content, false).await; });
        }
        Ok(Out::ok(json!({ "id": id, "name": name, "protectionLevel": level, "size": size }))
            .detail("documentId", id.clone()))
    })
    .await
}

/// `PUT /plugin-host/documents/:id` (`updatePluginDocument`).
pub(crate) async fn documents_update(h: Host, Path(id): Path<String>, bytes: Bytes) -> Response {
    if !v::id(&id, 0, 64) {
        return invalid();
    }
    let Some(b) = body_of(&bytes, v::documents_update) else {
        return invalid();
    };
    run(
        &h,
        "documents.update",
        Some("documents:write"),
        false,
        |a| async move {
            let with_id = |o: Out| o.detail("documentId", id.clone());
            let Some(doc) = find_in_scope(&a, &id).await? else {
                return Ok(with_id(not_found()));
            };
            let plugin = (doc.pointer("/metadata/source").and_then(Value::as_str)
                == Some("plugin"))
            .then(|| {
                doc.pointer("/metadata/sourceRef/plugin")
                    .and_then(Value::as_str)
            })
            .flatten();
            if plugin != Some(a.grant.plugin.as_str()) {
                return Ok(with_id(Out::refuse(
                    StatusCode::FORBIDDEN,
                    "A package updates only the documents it created",
                    "not_created_by_plugin",
                )));
            }
            let current = level_of(&doc);
            if current > a.grant.max_protection {
                return Ok(with_id(protection_refusal(current, a.grant.max_protection)));
            }
            if let Some(refused) = can_write(&a) {
                return Ok(with_id(refused));
            }
            let text = |k: &str| b.get(k).and_then(Value::as_str);
            let mime = doc
                .get("mimeType")
                .and_then(Value::as_str)
                .filter(|m| *m == "text/markdown" || *m == "text/plain")
                .unwrap_or("text/plain");
            let level = current.max(a.grant.read_level());
            let name = match text("name").filter(|n| !n.is_empty()) {
                Some(n) => document_name(n, mime),
                None => doc
                    .get("originalName")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            };
            let content = text("content").unwrap_or_default();
            let path = doc
                .get("storagePath")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            write_file(FsPath::new(&path), content).await?;
            let size = content.len();
            let updated: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "UPDATE documents d SET original_name = $4, size = $5, ocr_text = $6, summary = $7,
               protection_level = greatest(coalesce(d.protection_level, 4), $8),
               processed_at = date_trunc('milliseconds', clock_timestamp())
             WHERE d.id = $3::uuid AND {} RETURNING d.id::text",
                shared(&a)
            )))
            .bind(&a.principal.user_id)
            .bind(a.principal.workspace_id())
            .bind(&id)
            .bind(&name)
            .bind(i64::try_from(size).unwrap_or(i64::MAX))
            .bind(content)
            .bind(text("summary").map_or_else(|| head_500(content), str::to_owned))
            .bind(i16::from(level))
            .fetch_optional(&a.db)
            .await?;
            let Some(doc_id) = updated else {
                return Ok(with_id(not_found()));
            };
            {
                let (db, content) = (a.db.clone(), content.to_owned());
                let a2 = Authorized {
                    grant: std::sync::Arc::clone(&a.grant),
                    principal: a.principal.clone(),
                    db: a.db.clone(),
                };
                let (doc_id, path) = (doc_id.clone(), path.clone());
                tokio::spawn(async move {
                    index_document(&db, &a2, &doc_id, &path, &content, true).await;
                });
            }
            Ok(with_id(Out::ok(json!({
                "id": doc.get("id"), "name": name, "protectionLevel": level, "size": size,
            }))))
        },
    )
    .await
}

#[cfg(test)]
mod unit {
    use super::{document_name, head_500};

    #[test]
    fn document_name_matches_host_documents_ts() {
        assert_eq!(document_name("a/b\\c.md", "text/markdown"), "a b c.md");
        assert_eq!(document_name("  Report.TXT ", "text/plain"), "Report.txt");
        assert_eq!(document_name("...", "text/plain"), "document.txt");
        assert_eq!(document_name("x\u{1}\u{2}y", "text/markdown"), "x y.md");
        assert_eq!(document_name("Notes.markdown", "text/plain"), "Notes.txt");
        assert_eq!(
            document_name(&"é".repeat(200), "text/plain")
                .chars()
                .count(),
            154
        );
    }

    #[test]
    fn summary_head_counts_utf16_units() {
        assert_eq!(head_500(&"😀".repeat(300)).chars().count(), 250);
        assert_eq!(head_500("short"), "short");
    }
}
