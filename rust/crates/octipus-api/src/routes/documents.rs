//! `/api/documents` (`documentRoutes` of src/api/routes/documents.ts) over
//! `contentRepos(principal).documents` (`ScopedDocumentRepo`,
//! `SpaceDocumentRepo`) as SQL, `ingestDocument` (src/core/documents/ingest.ts)
//! and the `background_jobs` side of `DocumentQueue`
//! (src/core/documents/queue.ts): enqueue, drop and the queue's status.
//!
//! The processor that drains the queue (OCR, office formats, categorising,
//! summary, indexing: src/core/documents/processor.ts) is
//! [`super::documents_worker`]; an enqueue wakes it.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post};
use octipus_models::js;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::rows;
use super::notifications::query_map;
use super::sessions::repos_can;
use super::spaces::{Out, Refusal, done};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};
use crate::{AppState, NativeRoute};

/// `maxUploadSize`'s default.
const DEFAULT_MAX_UPLOAD: f64 = 52_428_800.0;

/// The `documents` tag's routes, for the native table.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("documents"),
    };
    vec![
        (r("POST", "/api/documents/upload"), post(upload)),
        (r("GET", "/api/documents"), get(list)),
        (r("GET", "/api/documents/"), get(list)),
        (r("GET", "/api/documents/{id}"), get(read)),
        (r("GET", "/api/documents/{id}/raw"), get(raw)),
        (r("DELETE", "/api/documents/{id}"), delete(remove)),
        (r("POST", "/api/documents/{id}/cancel"), post(cancel)),
    ]
}

fn auth_required() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Authentication required" }),
    )
}

fn not_found() -> Reply {
    Reply::status(
        StatusCode::NOT_FOUND,
        json!({ "error": "Document not found" }),
    )
}

/// A document row aliased `d`, in schema order, as drizzle returns it.
const DOC_JSON: &str = r#"json_build_object('id', d.id, 'userId', d.user_id, 'filename', d.filename,
    'originalName', d.original_name, 'mimeType', d.mime_type, 'size', d.size, 'category', d.category,
    'ocrText', d.ocr_text, 'summary', d.summary, 'status', d.status, 'storagePath', d.storage_path,
    'metadata', d.metadata,
    'createdAt', to_char(d.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'processedAt', to_char(d.processed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'workspaceId', d.workspace_id, 'protectionLevel', d.protection_level)::text"#;

/// The scope's rows of `documents d` (`scope.shared(documents, { byId })`):
/// `$1` user, `$2` workspace, `$3` admin. Personally the owner (an admin's
/// by-id read skips it) with the personal workspace rule; in a space its
/// rows, none for a guest.
pub(crate) fn scope_sql(p: &Principal, by_id: bool) -> &'static str {
    match &p.workspace {
        Some(Workspace::Shared { role, .. }) if role == "guest" => {
            "d.workspace_id = $2::uuid AND FALSE AND $1::text IS NOT NULL AND $3::bool IS NOT NULL"
        }
        Some(Workspace::Shared { .. }) => {
            "d.workspace_id = $2::uuid AND $1::text IS NOT NULL AND $3::bool IS NOT NULL"
        }
        _ if by_id => {
            "(d.user_id = $1 OR $3::bool)
             AND ($2::uuid IS NULL OR d.workspace_id = $2::uuid OR d.workspace_id IS NULL)
             AND (d.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = d.workspace_id AND pw.kind = 'personal'))"
        }
        _ => {
            "d.user_id = $1 AND $3::bool IS NOT NULL
             AND ($2::uuid IS NULL OR d.workspace_id = $2::uuid OR d.workspace_id IS NULL)
             AND (d.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = d.workspace_id AND pw.kind = 'personal'))"
        }
    }
}

/// `(user, workspace, admin)`: the binds of [`scope_sql`].
pub(crate) fn binds(p: &Principal) -> Option<(&str, Option<&str>, bool)> {
    let user = p.user.as_ref()?;
    let ws = match &p.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.as_str()),
        None => None,
    };
    Some((&user.id, ws, user.is_admin))
}

/// `findById` (`byId`).
async fn find(db: &PgPool, p: &Principal, id: &str) -> Result<Option<Value>, Failure> {
    let Some((user, ws, admin)) = binds(p) else {
        return Ok(None);
    };
    if !is_uuid(id) {
        return Ok(None);
    }
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {DOC_JSON} FROM documents d WHERE d.id = $4::uuid AND {} LIMIT 1",
        scope_sql(p, true)
    )))
    .bind(user)
    .bind(ws)
    .bind(admin)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `updateStatus(id, status, error)`: the write check, then the row.
async fn update_status(
    db: &PgPool,
    p: &Principal,
    id: &str,
    status: &str,
    error: Option<&str>,
) -> Out<bool> {
    repos_can(p, "write")?;
    let Some((user, ws, admin)) = binds(p) else {
        return Ok(false);
    };
    let done = sqlx::query(AssertSqlSafe(format!(
        "UPDATE documents d SET status = $5::document_status,
           metadata = CASE WHEN $6::text IS NULL THEN d.metadata ELSE jsonb_build_object('error', $6::text) END
         WHERE d.id = $4::uuid AND {}",
        scope_sql(p, true)
    )))
    .bind(user)
    .bind(ws)
    .bind(admin)
    .bind(id)
    .bind(status)
    .bind(error.filter(|e| !e.is_empty()))
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// `DocumentQueue.removeFromQueue`: drops a `queued` job of the document.
pub(crate) async fn drop_queued(db: &PgPool, document_id: &str) -> Result<bool, sqlx::Error> {
    let n = sqlx::query(
        "DELETE FROM background_jobs WHERE kind = 'document' AND status = 'queued'
           AND payload ->> 'documentId' = $1",
    )
    .bind(document_id)
    .execute(db)
    .await?
    .rows_affected();
    if n > 0 {
        tracing::info!(document_id, "Document removed from queue");
    }
    Ok(n > 0)
}

/// `DocumentQueue.getStatus()`: the depth across every process and this
/// process's worker ([`super::documents_worker`]).
async fn queue_status(db: &PgPool) -> Result<Value, Failure> {
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM background_jobs WHERE kind = 'document' AND status = 'queued'",
    )
    .fetch_one(db)
    .await?;
    Ok(match super::documents_worker::current() {
        Some(id) => json!({ "queueLength": queued, "isProcessing": true, "currentDocumentId": id }),
        None => json!({ "queueLength": queued, "isProcessing": false }),
    })
}

// ── settings and paths ───────────────────────────────────────────────────

async fn setting(state: &AppState, key: &str) -> Option<Value> {
    let snap = state.native.as_ref()?.settings().current().await?;
    snap.service.get(key).cloned()
}

/// `maxDocumentSize()`: `workspace.maxUploadSize || 52428800`.
pub(crate) async fn max_document_size(state: &AppState) -> f64 {
    setting(state, "workspace.maxUploadSize")
        .await
        .and_then(|v| v.as_f64())
        .filter(|n| *n != 0.0 && !n.is_nan())
        .unwrap_or(DEFAULT_MAX_UPLOAD)
}

/// `resolve(workspace.documentsPath || './workspace/documents')`.
pub(super) async fn documents_root(state: &AppState) -> PathBuf {
    let env = state
        .native
        .as_ref()
        .map_or_else(|| state.env(), |native| native.settings().env());
    let configured = setting(state, "workspace.documentsPath").await;
    let path = match configured.as_ref().and_then(Value::as_str) {
        Some("") => PathBuf::from("./workspace/documents"),
        Some(path) => PathBuf::from(path),
        None => match env.get("DOCUMENTS_PATH").filter(|path| !path.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => env
                .get("HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(std::env::home_dir)
                .map_or_else(
                    || PathBuf::from("./workspace/documents"),
                    |home| home.join(".octipus/workspace/documents"),
                ),
        },
    };
    std::path::absolute(&path).unwrap_or(path)
}

/// `uploadDirectory()`: the workspace's `uncategorized` folder of the
/// per-user layout, or the space's.
fn upload_directory(root: &FsPath, p: &Principal, user: &str) -> PathBuf {
    match &p.workspace {
        Some(Workspace::Shared { id, .. }) => root.join("spaces").join(id),
        Some(Workspace::Personal { id }) => {
            root.join("users").join(user).join("workspaces").join(id)
        }
        None => root
            .join("users")
            .join(user)
            .join("workspaces")
            .join("default"),
    }
    .join("uncategorized")
}

/// Node's `path.extname` of a base name.
fn extname(name: &str) -> &str {
    let trimmed = name.trim_start_matches('.');
    match trimmed.rfind('.') {
        Some(i) => &trimmed[i..],
        None => "",
    }
}

/// `originalName.replace(/[\u0000-\u001f/\\]+/g, '_').slice(0, 255) || 'upload'`.
fn clean_name(raw: &str) -> String {
    let mut out = String::new();
    let mut run = false;
    for c in raw.chars() {
        if c <= '\u{1f}' || c == '/' || c == '\\' {
            if !run {
                out.push('_');
            }
            run = true;
        } else {
            out.push(c);
            run = false;
        }
    }
    // ponytail: a cut through an astral character keeps it whole where
    // JavaScript keeps a lone surrogate.
    let name = &out[..js::utf16_to_byte(&out, 255)];
    if name.is_empty() {
        "upload".into()
    } else {
        name.to_owned()
    }
}

/// One file to ingest.
pub(crate) struct IngestInput<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) original_name: &'a str,
    pub(crate) mime_type: &'a str,
    pub(crate) protection_level: Option<i64>,
    pub(crate) metadata: Option<Value>,
}

/// `ingestDocument`: the file under the scope's upload directory, the row,
/// then the queue's job. A write the role refuses is a `SpaceError`; a file
/// over the limit `Err(Ok(message))` (`IngestError`); a stored file whose
/// job could not be written comes back `failed`.
pub(crate) async fn ingest(
    state: &AppState,
    p: &Principal,
    input: IngestInput<'_>,
) -> Out<Result<Value, String>> {
    repos_can(p, "write")?;
    let Some((user, ws, _)) = binds(p) else {
        return Err(Refusal::Reply(auth_required()));
    };
    let db = state.db()?;
    let max = max_document_size(state).await;
    #[allow(clippy::cast_precision_loss)]
    if input.bytes.len() as f64 > max {
        return Ok(Err(format!(
            "File too large (max {}MB)",
            (max / 1_048_576.0).round()
        )));
    }
    let dir = upload_directory(&documents_root(state).await, p, user);
    let original = clean_name(input.original_name);
    let ext = extname(&original);
    let ext = &ext[..js::utf16_to_byte(ext, 20)];
    let unique = format!("{}{ext}", uuid::Uuid::new_v4());
    let path = dir.join(&unique);
    let io = |e: std::io::Error| Refusal::Fail(Failure::internal(e.to_string()));
    tokio::fs::create_dir_all(&dir).await.map_err(io)?;
    tokio::fs::write(&path, input.bytes).await.map_err(io)?;
    let path_text = path.to_string_lossy().into_owned();
    let mime = if input.mime_type.is_empty() {
        "application/octet-stream"
    } else {
        input.mime_type
    };
    // `writeWorkspace()`: the space, or the personal workspace (or none).
    let (id, workspace): (String, Option<String>) = sqlx::query_as(
        "INSERT INTO documents (user_id, filename, original_name, mime_type, size, storage_path,
           status, protection_level, metadata, workspace_id)
         VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7::smallint, COALESCE($8::jsonb, '{}'::jsonb), $9::uuid)
         RETURNING id::text, workspace_id::text",
    )
    .bind(user)
    .bind(&unique)
    .bind(&original)
    .bind(mime)
    .bind(i32::try_from(input.bytes.len()).unwrap_or(i32::MAX))
    .bind(&path_text)
    .bind(input.protection_level)
    .bind(input.metadata.as_ref().map(Value::to_string))
    .bind(ws)
    .fetch_one(db)
    .await?;
    let queued = sqlx::query(
        "INSERT INTO background_jobs (kind, status, user_id, workspace_id, title, payload)
         VALUES ('document', 'queued', $1::uuid, $2::uuid, $3, jsonb_build_object('documentId', $4::text))",
    )
    .bind(user)
    .bind(workspace.as_deref())
    .bind(&original)
    .bind(&id)
    .execute(db)
    .await;
    if let Err(err) = queued {
        let reason = format!("Could not queue for processing: {err}");
        tracing::error!(%err, document_id = id, "Document stored but not queued");
        if let Err(e) = update_status(db, p, &id, "failed", Some(&reason)).await
            && let Refusal::Fail(f) = e
        {
            tracing::warn!(%f, document_id = id, "could not mark the unqueued document failed");
        }
        return Ok(Ok(
            json!({ "id": id, "filename": original, "status": "failed", "error": reason }),
        ));
    }
    super::documents_worker::kick();
    tracing::info!(document_id = id, "Document enqueued");
    Ok(Ok(
        json!({ "id": id, "filename": original, "status": "queued" }),
    ))
}

// ── routes ───────────────────────────────────────────────────────────────

/// One `multipart/form-data` part: `(name, filename, type, bytes)`;
/// `filename` is `None` for a text field.
type Part = (String, Option<String>, String, Vec<u8>);

/// The parts of a `multipart/form-data` body (`None`: not one).
// ponytail: the browser FormData shape only (quoted name/filename, CRLF
// framing), as `sessions::files`; share one parser when that one goes public.
fn multipart(headers: &HeaderMap, body: &[u8]) -> Option<Vec<Part>> {
    let ct = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    if !ct.to_ascii_lowercase().starts_with("multipart/form-data") {
        return None;
    }
    let boundary = ct
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))?
        .trim_matches('"');
    let delim = format!("--{boundary}").into_bytes();
    let find = |hay: &[u8], needle: &[u8], from: usize| {
        hay.get(from..)?
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|i| i + from)
    };
    let mut parts = vec![];
    let mut at = find(body, &delim, 0)? + delim.len();
    loop {
        if body.get(at..at + 2) == Some(b"--") {
            return Some(parts);
        }
        let head_start = at + 2;
        let head_end = find(body, b"\r\n\r\n", head_start)?;
        let head = String::from_utf8_lossy(&body[head_start..head_end]).into_owned();
        let next = find(body, &[b"\r\n".as_slice(), &delim].concat(), head_end + 4)?;
        // The last Content-Disposition line wins, as undici resets on each.
        let mut disposition = None;
        for line in head.split("\r\n") {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("content-disposition")
            {
                disposition = Some(form_data_params(v)?);
            }
        }
        let ctype = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-type")
                    .then(|| v.trim().to_owned())
            })
            .unwrap_or_default();
        // undici: a part without a named form-data disposition fails the form.
        let (name, filename) = disposition?;
        parts.push((name, filename, ctype, body[head_end + 4..next].to_vec()));
        at = next + 2 + delim.len();
    }
}

/// RFC 7230 `tchar`.
fn is_token(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)
}

/// A `Content-Disposition: form-data; ...` value as undici's
/// `parseMultipartFormDataHeaders` reads it: `(name, filename)`, quoted,
/// token or RFC 5987 (`filename*=utf-8''...`, preferred) parameters, in any
/// order; `None` where undici fails the whole form.
fn form_data_params(value: &str) -> Option<(String, Option<String>)> {
    let b = value.trim_start_matches([' ', '\t']).as_bytes();
    let mut i = 0;
    let take = |i: &mut usize, keep: &dyn Fn(u8) -> bool| {
        let from = *i;
        while *i < b.len() && keep(b[*i]) {
            *i += 1;
        }
        &b[from..*i]
    };
    if !take(&mut i, &is_token).eq_ignore_ascii_case(b"form-data") {
        return None;
    }
    let (mut name, mut filename, mut extended) = (None, None, false);
    while i < b.len() {
        // `parseContentDispositionAttribute`.
        if b[i] == b';' {
            i += 1;
        }
        take(&mut i, &|c| c == b' ' || c == b'\t');
        let attr = take(&mut i, &|c| is_token(c) && c != b'=' && c != b'*').to_ascii_lowercase();
        if attr.is_empty() {
            break;
        }
        let star = b.get(i) == Some(&b'*');
        if star {
            i += 1;
        }
        if b.get(i) != Some(&b'=') {
            break;
        }
        i += 1;
        take(&mut i, &|c| c == b' ' || c == b'\t');
        let value = if star {
            let raw =
                String::from_utf8_lossy(take(&mut i, &|c| c != b' ' && c != b';')).into_owned();
            let (charset, rest) = raw.split_once('\'')?;
            let (_, encoded) = rest.split_once('\'')?;
            if !charset.eq_ignore_ascii_case("utf-8") {
                return None;
            }
            uri_component(encoded)?
        } else if b.get(i) == Some(&b'"') {
            i += 1;
            let raw = String::from_utf8_lossy(take(&mut i, &|c| c != b'"')).into_owned();
            if b.get(i) != Some(&b'"') {
                return None;
            }
            i += 1;
            percent_marks(&raw)
        } else {
            String::from_utf8_lossy(take(&mut i, &|c| is_token(c) && c != b';')).into_owned()
        };
        match attr.as_slice() {
            b"name" => name = Some(value),
            b"filename" if star => {
                filename = Some(value);
                extended = true;
            }
            b"filename" if !extended => filename = Some(value),
            _ => {}
        }
    }
    // After the parameters the header line must end (undici: "expected CRLF").
    if i < b.len() {
        return None;
    }
    Some((name?, filename))
}

/// `decodeURIComponent`; `None` where it throws (a bad escape, not UTF-8).
fn uri_component(encoded: &str) -> Option<String> {
    let (b, mut out, mut i) = (encoded.as_bytes(), Vec::with_capacity(encoded.len()), 0);
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b
                .get(i + 1..i + 3)
                .filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
            out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// undici's `%0A`, `%0D` (any case) and `%22` in a quoted parameter.
fn percent_marks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 1..at + 3);
        match code.map(str::to_ascii_uppercase).as_deref() {
            Some("0A") => out.push('\n'),
            Some("0D") => out.push('\r'),
            _ if code == Some("22") => out.push('"'),
            _ => {
                out.push('%');
                rest = &rest[at + 1..];
                continue;
            }
        }
        rest = &rest[at + 3..];
    }
    out.push_str(rest);
    out
}

/// `POST /api/documents/upload`: `files` (one or more), `protectionLevel`
/// (`^[1-4]$`).
pub(crate) async fn upload(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let invalid = || Failure::Validation("body".into());
    let parts = multipart(&headers, &bytes).ok_or_else(invalid)?;
    let files: Vec<&Part> = parts.iter().filter(|p| p.0 == "files").collect();
    if files.is_empty() || files.iter().any(|f| f.1.is_none()) {
        return Err(invalid());
    }
    let level = match parts.iter().rfind(|p| p.0 == "protectionLevel") {
        None => None,
        Some((_, None, _, v)) if matches!(v.as_slice(), [b'1'..=b'4']) => {
            Some(i64::from(v[0] - b'0'))
        }
        Some(_) => return Err(invalid()),
    };
    if p.user.is_none() {
        return Ok(auth_required());
    }
    done(
        async {
            repos_can(&p, "write")?;
            let max = max_document_size(&state).await;
            let mut uploaded = vec![];
            for (_, name, ctype, data) in files {
                let original = name.as_deref().filter(|n| !n.is_empty());
                #[allow(clippy::cast_precision_loss)]
                if data.len() as f64 > max {
                    uploaded.push(json!({
                        "id": "",
                        "filename": original.unwrap_or("unknown"),
                        "status": format!("File too large (max {}MB)", (max / 1_048_576.0).round()),
                    }));
                    continue;
                }
                let input = IngestInput {
                    bytes: data,
                    original_name: original.unwrap_or("upload"),
                    mime_type: ctype,
                    protection_level: level,
                    metadata: None,
                };
                match ingest(&state, &p, input).await? {
                    Ok(result) => {
                        if result.get("error").is_none() {
                            tracing::info!(document_id = %result["id"], size = data.len(), "Document uploaded");
                        }
                        uploaded.push(result);
                    }
                    Err(message) => return Err(Refusal::Fail(Failure::internal(message))),
                }
            }
            Ok(Reply::ok(json!({ "uploaded": uploaded })))
        }
        .await,
    )
}

/// `GET /api/documents?limit&category&status`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    let Some((user, ws, admin)) = binds(&p) else {
        return Ok(auth_required());
    };
    let q = query_map(query.as_deref());
    // Drizzle omits LIMIT when parseInt yields NaN or a negative number.
    let limit = match q.get("limit").filter(|l| !l.is_empty()) {
        None => Some(50.0),
        Some(l) => js::parse_int(l).filter(|limit| *limit >= 0.0),
    };
    let category = q.get("category").filter(|c| !c.is_empty());
    let db = state.db()?;
    #[allow(clippy::cast_possible_truncation)]
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', d.id, 'originalName', d.original_name, 'mimeType', d.mime_type,
           'size', d.size, 'category', d.category, 'status', d.status,
           'protectionLevel', d.protection_level, 'summary', d.summary,
           'createdAt', to_char(d.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
           'processedAt', to_char(d.processed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text
         FROM documents d WHERE {} AND ($4::text IS NULL OR d.category = $4)
         ORDER BY d.created_at DESC LIMIT $5",
        scope_sql(&p, false)
    )))
    .bind(user)
    .bind(ws)
    .bind(admin)
    .bind(category)
    .bind(limit.map(|value| value as i64))
    .fetch_all(db)
    .await?;
    let mut documents = rows(&texts)?;
    if let Some(status) = q.get("status").filter(|s| !s.is_empty()) {
        documents.retain(|d| d["status"].as_str() == Some(status));
    }
    Ok(Reply::ok(json!({
        "documents": documents,
        "queue": queue_status(db).await?,
    })))
}

/// `GET /api/documents/{id}`.
pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if p.user.is_none() {
        return Ok(auth_required());
    }
    let Some(d) = find(state.db()?, &p, &id).await? else {
        return Ok(not_found());
    };
    let pick = [
        "id",
        "originalName",
        "filename",
        "mimeType",
        "size",
        "category",
        "status",
        "ocrText",
        "summary",
        "protectionLevel",
        "storagePath",
        "metadata",
        "createdAt",
        "processedAt",
    ];
    Ok(Reply::ok(Value::Object(
        pick.iter()
            .map(|k| ((*k).to_owned(), d[*k].clone()))
            .collect(),
    )))
}

/// `GET /api/documents/{id}/raw?download=1`: the stored file.
pub(crate) async fn raw(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, Failure> {
    if p.user.is_none() {
        return Ok(auth_required().into_response());
    }
    let Some(d) = find(state.db()?, &p, &id).await? else {
        return Ok(not_found().into_response());
    };
    let path = d["storagePath"].as_str().unwrap_or_default();
    let data = match tokio::fs::read(path).await {
        Ok(data) if !path.is_empty() => data,
        _ => {
            return Ok(Reply::status(
                StatusCode::GONE,
                json!({ "error": "File no longer available on disk" }),
            )
            .into_response());
        }
    };
    let disposition = if query_map(query.as_deref())
        .get("download")
        .map(String::as_str)
        == Some("1")
    {
        "attachment"
    } else {
        "inline"
    };
    let encoded = js::encode_uri_component(d["originalName"].as_str().unwrap_or_default());
    let mime = d["mimeType"]
        .as_str()
        .filter(|m| !m.is_empty())
        .unwrap_or("application/octet-stream");
    let mut res = Response::new(Body::from(data));
    let h = res.headers_mut();
    let value = |s: String| {
        HeaderValue::from_str(&s).unwrap_or(HeaderValue::from_static("application/octet-stream"))
    };
    h.insert(header::CONTENT_TYPE, value(mime.to_owned()));
    h.insert(
        header::CONTENT_DISPOSITION,
        value(format!(
            "{disposition}; filename=\"{encoded}\"; filename*=UTF-8''{encoded}"
        )),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=60"),
    );
    Ok(res)
}

/// `DELETE /api/documents/{id}`: the queued job, the file, then the row.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some((user, ws, admin)) = binds(&p) else {
        return Ok(auth_required());
    };
    let db = state.db()?;
    let Some(d) = find(db, &p, &id).await? else {
        return Ok(not_found());
    };
    done(
        async {
            // Deviation: Node removes the job and the file before the
            // repository's write check, so a reader's refused delete still
            // loses the file. Checked first here.
            repos_can(&p, "write")?;
            drop_queued(db, &id).await?;
            if let Some(path) = d["storagePath"].as_str().filter(|s| !s.is_empty())
                && let Err(err) = tokio::fs::remove_file(path).await
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%err, storage_path = path, "Failed to delete file from disk");
            }
            sqlx::query(AssertSqlSafe(format!(
                "DELETE FROM documents d WHERE d.id = $4::uuid AND {}",
                scope_sql(&p, true)
            )))
            .bind(user)
            .bind(ws)
            .bind(admin)
            .bind(&id)
            .execute(db)
            .await?;
            tracing::info!(document_id = id, "Document deleted");
            Ok(Reply::ok(json!({ "success": true })))
        }
        .await,
    )
}

/// `POST /api/documents/{id}/cancel`.
pub(crate) async fn cancel(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if p.user.is_none() {
        return Ok(auth_required());
    }
    let db = state.db()?;
    let Some(d) = find(db, &p, &id).await? else {
        return Ok(not_found());
    };
    let status = d["status"].as_str().unwrap_or_default();
    done(
        async {
            match status {
                "queued" => {
                    // Deviation: Node drops the job before the write check.
                    repos_can(&p, "write")?;
                    drop_queued(db, &id).await?;
                    update_status(db, &p, &id, "failed", Some("Cancelled by user")).await?;
                    Ok(Reply::ok(
                        json!({ "success": true, "action": "removed_from_queue" }),
                    ))
                }
                "processing" => {
                    update_status(db, &p, &id, "failed", Some("Cancelled by user")).await?;
                    Ok(Reply::ok(
                        json!({ "success": true, "action": "marked_cancelled" }),
                    ))
                }
                other => Ok(Reply::ok(
                    json!({ "success": false, "error": format!("Document is already {other}") }),
                )),
            }
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn documents_use_the_node_default_home_and_environment_override() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_str().unwrap();
        let origin = "http://127.0.0.1:1".parse().unwrap();
        let state =
            AppState::new(None, &origin, None)
                .unwrap()
                .with_env(octipus_core::config::Env::from([(
                    "HOME".into(),
                    home_path.into(),
                )]));
        assert_eq!(
            documents_root(&state).await,
            home.path().join(".octipus/workspace/documents")
        );

        let documents = home.path().join("custom");
        let state = state.with_env(octipus_core::config::Env::from([(
            "DOCUMENTS_PATH".into(),
            documents.to_str().unwrap().into(),
        )]));
        assert_eq!(documents_root(&state).await, documents);
    }

    #[test]
    fn names_follow_node() {
        assert_eq!(extname("a.pdf"), ".pdf");
        assert_eq!(extname(".bashrc"), "");
        assert_eq!(extname("a."), ".");
        assert_eq!(extname("noext"), "");
        assert_eq!(clean_name("a/b\\c\u{1}\u{2}d.txt"), "a_b_c_d.txt");
        assert_eq!(clean_name(""), "upload");
        assert_eq!(js::utf16_len(&clean_name(&"x".repeat(300))), 255);
    }

    #[test]
    fn disposition_params_follow_undici() {
        // Each pinned against node 26's `Request.formData()` (undici).
        let p = |v: &str| form_data_params(v);
        let named = |n: &str, f: &str| Some((n.to_owned(), Some(f.to_owned())));
        assert_eq!(
            p(r#"form-data; name="files"; filename="a;b.txt""#),
            named("files", "a;b.txt")
        );
        assert_eq!(
            p(r#"form-data; filename="x;name=evil.txt"; name="files""#),
            named("files", "x;name=evil.txt")
        );
        assert_eq!(
            p(r#"form-data; name="files"; filename="r%22q.txt""#),
            named("files", "r\"q.txt")
        );
        assert_eq!(
            p(r#"form-data; name="fi;les"; filename="n.txt""#),
            named("fi;les", "n.txt")
        );
        assert_eq!(
            p("form-data; name=files; filename=plain.txt"),
            named("files", "plain.txt")
        );
        assert_eq!(
            p(r#"form-data; name="files"; filename*=UTF-8''%C3%A4.txt; filename="fallback.txt""#),
            named("files", "\u{e4}.txt")
        );
        assert_eq!(
            p(r#"form-data; name="files"; filename="a\\b.txt""#),
            named("files", r"a\\b.txt")
        );
        assert_eq!(p(r#"form-data; name="f""#), Some(("f".to_owned(), None)));
        // undici fails the whole form on these.
        assert_eq!(
            p(r#"form-data; name="files"; filename="say \"hi\".txt""#),
            None
        );
        assert_eq!(p(r#"form-data; filename="x.txt""#), None);
        assert_eq!(p(r#"attachment; name="f""#), None);
        assert_eq!(p("form-data; name=\"f\"; filename*=UTF-8''%zz"), None);
    }

    #[test]
    fn multipart_reads_files_and_fields() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/form-data; boundary=XX"),
        );
        let body = b"--XX\r\nContent-Disposition: form-data; name=\"files\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nhello\r\n--XX\r\nContent-Disposition: form-data; name=\"protectionLevel\"\r\n\r\n2\r\n--XX--\r\n";
        let parts = multipart(&h, body).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].1.as_deref(), Some("a.txt"));
        assert_eq!(parts[0].3, b"hello");
        assert_eq!(parts[1].1, None);
        assert_eq!(parts[1].3, b"2");
    }
}
