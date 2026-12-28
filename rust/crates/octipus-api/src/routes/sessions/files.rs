//! The session file view, the Changes tab and chat uploads:
//! src/core/{session-files,session-changes,chat-uploads}.ts over
//! `WorkspaceFS.forSession` (src/security/workspace-fs.ts).
//!
//! A session in an SSH execution environment reaches its files through
//! Node's remote filesystem operations, which are not ported; this process
//! answers 500 for those (deviation, owner c9764a53).

use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use octipus_tools::paths::{relative, resolve};
use octipus_tools::workspace_fs::WorkspaceFs;
use serde_json::{Value, json};

use super::super::notifications::query_map;
use super::super::spaces::{Out, Read, Refusal, Sp, done, membership};
use super::{
    Session, body_object, environment_for, find_scoped, is_shared_workspace, may_act, not_found,
    opt_string, reply, repos_can, space_of, user_of,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::project_folder::Error as ProjectError;

/// `MAX_FILE_BYTES`.
const MAX_FILE: u64 = 1024 * 1024;
/// `MAX_CHAT_UPLOAD_BYTES`.
const MAX_UPLOAD: usize = 10 * 1024 * 1024;
/// `SESSION_CHANGES_MAX_FILES`, `SESSION_CHANGE_DIFF_MAX_BYTES`.
const MAX_CHANGES: usize = 500;
const MAX_DIFF: usize = 512 * 1024;

#[cfg(test)]
#[path = "files/tests.rs"]
mod qa_tests;

#[path = "files/products.rs"]
mod products;

/// A `SessionFileError`: status, code, message.
struct FileError(StatusCode, &'static str, String);

impl FileError {
    fn refusal(self, with_code: bool) -> Refusal {
        let body = if with_code {
            json!({ "error": self.2, "code": self.1 })
        } else {
            json!({ "error": self.2 })
        };
        reply(self.0, body)
    }
}

/// `mapFsError` for an I/O error.
fn io_error(e: &std::io::Error) -> Result<FileError, Failure> {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => Ok(FileError(
            StatusCode::NOT_FOUND,
            "not_found",
            "File not found".into(),
        )),
        ErrorKind::IsADirectory => Ok(FileError(
            StatusCode::BAD_REQUEST,
            "is_directory",
            "Path is a directory".into(),
        )),
        ErrorKind::PermissionDenied => Ok(FileError(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Permission denied".into(),
        )),
        _ => Err(Failure::internal(e.to_string())),
    }
}

fn resolve_in(fs: &WorkspaceFs, path: &str) -> Result<String, FileError> {
    fs.resolve(path).map_err(|_| {
        FileError(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            fs.refusal_message(path),
        )
    })
}

/// The session's environment, read the way `executionEnvironmentFor` does
/// (none in a space).
async fn session_environment(
    state: &AppState,
    p: &Principal,
    s: &Session,
) -> Result<Option<Value>, Failure> {
    if space_of(p).is_some() || is_shared_workspace(state.db()?, s.workspace_id()).await? {
        return Ok(None);
    }
    let all = super::configured_environments(state).await?;
    environment_for(&all, s.user_id(), s.workspace_id(), &s.context())
        .map(|e: Option<&Value>| e.cloned())
        .map_err(Failure::Internal)
}

fn is_ssh(env: Option<&Value>) -> bool {
    env.and_then(|e| e.get("backend")).and_then(Value::as_str) == Some("ssh")
}

fn remote_unported() -> Refusal {
    Refusal::Fail(Failure::internal(
        "remote filesystem operations of an SSH environment are not served by this process",
    ))
}

/// `WorkspaceFS.forSession(session, spaceAccessOf(principal), { extraAllowedPrefixes })`.
pub(crate) async fn session_fs(
    state: &AppState,
    p: &Principal,
    s: &Session,
    extra: &[String],
) -> Out<WorkspaceFs> {
    let sp = Sp::new(state).await?;
    let config = super::super::tools::workspace_config(
        &state
            .native
            .as_ref()
            .ok_or_else(|| Failure::internal("native route without a database"))?
            .settings()
            .current()
            .await
            .ok_or_else(|| Failure::internal("no settings snapshot"))?
            .service,
    );
    let space = space_of(p);
    if let Some((ws, ..)) = space
        && Some(ws) != s.workspace_id()
    {
        return Err(Refusal::Fail(Failure::internal(format!(
            "space access for {ws} does not open a session of workspace {}",
            s.workspace_id().unwrap_or("default")
        ))));
    }
    if is_shared_workspace(sp.db, s.workspace_id()).await? {
        let (Some((ws, role, _)), Some(user)) = (space, p.user.as_ref()) else {
            return Err(Refusal::Fail(Failure::internal(
                "session of a space opened without the requester's space access",
            )));
        };
        let guest = if role == "guest" {
            let mut c = sp.db.acquire().await?;
            let m = membership(&mut c, sp.hosts(), &user.id, ws, Read::default()).await?;
            Some(
                m.and_then(|m| m.scope)
                    .map(|s| s.folders)
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        return WorkspaceFs::for_space(&config, ws, guest)
            .map_err(|e| Refusal::Fail(Failure::internal(e)));
    }
    let ctx = s.context();
    let refused = |e: ProjectError| match e {
        // The session's own state is in the way, not this request.
        ProjectError::Refused(why) => reply(
            StatusCode::CONFLICT,
            json!({ "error": why, "code": "project_folder" }),
        ),
        ProjectError::Failed(why) => Refusal::Fail(Failure::internal(why)),
    };
    let env = session_environment(state, p, s).await?;
    if let Some(env) = env {
        if is_ssh(Some(&env)) {
            return Err(Refusal::Fail(Failure::internal(
                "This session uses a remote environment. Use the remote filesystem tools.",
            )));
        }
        let project = crate::project_folder::named_in_environment(&ctx);
        return crate::project_folder::in_environment(&env, project)
            .map(|files| files.with_extra(extra))
            .map_err(refused);
    }
    let attachments = crate::project_folder::still_allowed(
        state,
        s.user_id(),
        s.workspace_id(),
        goal_attachments(sp.db, s).await?,
    )
    .await
    .map_err(|why| Refusal::Fail(Failure::internal(why)))?;
    if let Some(project) = crate::project_folder::named(&ctx) {
        let folder = crate::project_folder::resolve(state, s.user_id(), s.workspace_id(), project)
            .await
            .map_err(refused)?;
        return Ok(WorkspaceFs::at(&folder, extra).with_files(attachments));
    }
    // `forPrincipal(agentPrincipal(session))`: the owner's workspace.
    let segment = match s.workspace_id() {
        None => "default".to_owned(),
        Some(ws) => sqlx::query_scalar::<_, String>(
            "SELECT files_dir FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid AND kind = 'personal'",
        )
        .bind(ws)
        .bind(s.user_id())
        .fetch_optional(sp.db)
        .await?
        .ok_or_else(|| {
            Failure::internal(format!(
                "workspace {ws} of user {} is not loaded; resolve it through the workspace manager first",
                s.user_id()
            ))
        })?,
    };
    let data_root = resolve(&[if config.root_path.is_empty() {
        "./workspace"
    } else {
        &config.root_path
    }]);
    let root = resolve(&[
        &data_root,
        "users",
        s.user_id(),
        "workspaces",
        &segment,
        "files",
    ]);
    Ok(WorkspaceFs::with_root(&root, extra).with_files(attachments))
}

/// The folder of the media the app made for the owner of a session that works
/// in a project: it stays in the workspace files, so the project's own files
/// do not reach it. For reading only; `None` when there is none, or when a
/// link leads elsewhere.
async fn made_media(state: &AppState, s: &Session) -> Result<Option<String>, Failure> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let paths = crate::routes::workspace::config_paths(native).await?;
    let root =
        crate::repo_graph::personal_files_root(&native.db, &paths, s.user_id(), s.workspace_id())
            .await?;
    let Ok(root) = std::fs::canonicalize(&root) else {
        return Ok(None);
    };
    let media = root.join(".octipus/media");
    Ok(std::fs::canonicalize(&media)
        .is_ok_and(|real| real == media)
        .then(|| media.to_string_lossy().into_owned()))
}

/// The attachments of the Companion goal that created this session, from the
/// owner's goal itself: a session's context can be edited by its user.
async fn goal_attachments(db: &sqlx::PgPool, s: &Session) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT f->>'path' FROM companion_session_links l
           JOIN companion_goals g ON g.id = l.goal_id
           CROSS JOIN LATERAL jsonb_array_elements(g.attachments) f
          WHERE l.session_id = $1::uuid AND l.origin = 'created'
            AND g.user_id = $2::uuid AND g.workspace_id = $3::uuid AND f->>'path' IS NOT NULL",
    )
    .bind(s.id())
    .bind(s.user_id())
    .bind(s.workspace_id())
    .fetch_all(db)
    .await
}

/// `computeVersion(content, mtimeMs)`.
fn version(content: &[u8], meta: &std::fs::Metadata) -> String {
    let ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis());
    let mut buf = content.to_vec();
    buf.extend_from_slice(ms.to_string().as_bytes());
    octipus_security::crypto::sha256_hex(&buf)[..16].to_owned()
}

fn modified_at(meta: &std::fs::Metadata) -> String {
    meta.modified()
        .map(chrono::DateTime::<chrono::Utc>::from)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

fn mime(ext: &str) -> (Option<&'static str>, Option<&'static str>) {
    let image = match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        _ => None,
    };
    let audio = match ext {
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "ogg" | "oga" | "opus" => Some("audio/ogg"),
        "m4a" => Some("audio/mp4"),
        "flac" => Some("audio/flac"),
        "webm" => Some("audio/webm"),
        _ => None,
    };
    (image, audio)
}

/// `extname(p).toLowerCase()` without the dot.
fn ext_of(p: &str) -> String {
    let name = p.rsplit('/').next().unwrap_or_default();
    match name.rfind('.') {
        Some(i) if i > 0 => name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// How `GET /files` answers a file (`view`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    /// For the file view: text, or the bytes of what a browser shows.
    Full,
    /// An image at reading size, for a thumbnail; other files as [`View::Full`].
    Preview,
    /// The bytes of any file.
    Download,
}

/// `image` at reading size, from the workspace's media cache.
fn preview(fs: &WorkspaceFs, image: &[u8]) -> Result<(Vec<u8>, &'static str), String> {
    use octipus_models::media::{MEDIA_CACHE_DIR, MediaError, normalize_image_bytes};
    let (_, cache) = fs
        .kept(MEDIA_CACHE_DIR)
        .map_err(|_| fs.refusal_message(MEDIA_CACHE_DIR))?;
    let copy = normalize_image_bytes(image, &cache).map_err(|e| match e {
        MediaError::Refused(m) | MediaError::Failed(m) => m,
    })?;
    let bytes = std::fs::read(&copy.path).map_err(|e| e.to_string())?;
    Ok((bytes, copy.mime_type))
}

/// `readSessionFile(fs, path)`.
fn read_session_file(
    fs: &WorkspaceFs,
    path: &str,
    view: View,
) -> Result<Result<Value, FileError>, Failure> {
    let resolved = match resolve_in(fs, path) {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let meta = match std::fs::metadata(&resolved) {
        Ok(m) => m,
        Err(e) => return io_error(&e).map(Err),
    };
    if meta.is_dir() {
        let mut entries: Vec<(bool, String, Value)> = vec![];
        for d in std::fs::read_dir(&resolved).map_err(|e| Failure::internal(e.to_string()))? {
            let d = d.map_err(|e| Failure::internal(e.to_string()))?;
            let name = d.file_name().to_string_lossy().into_owned();
            let is_dir = d.file_type().is_ok_and(|t| t.is_dir());
            let mut entry = json!({
                "name": name,
                "path": format!("{}/{name}", path.trim_end_matches('/')),
                "isDirectory": is_dir,
            });
            if !is_dir && let Ok(m) = std::fs::metadata(d.path()) {
                entry["size"] = json!(m.len());
            }
            entries.push((is_dir, name, entry));
        }
        // ponytail: byte order where Node uses `localeCompare`; equal for ASCII names of one case.
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let entries: Vec<Value> = entries.into_iter().map(|e| e.2).collect();
        return Ok(Ok(
            json!({ "type": "directory", "path": resolved, "entries": entries }),
        ));
    }
    let ext = ext_of(&resolved);
    let (image, audio) = mime(&ext);
    let pdf = (ext == "pdf").then_some("application/pdf");
    let cap = if view == View::Download || image.or(audio).or(pdf).is_some() {
        10 * MAX_FILE
    } else {
        MAX_FILE
    };
    if meta.len() > cap {
        return Ok(Ok(
            json!({ "type": "too-large", "path": resolved, "size": meta.len() }),
        ));
    }
    let buf = match std::fs::read(&resolved) {
        Ok(b) => b,
        Err(e) => return io_error(&e).map(Err),
    };
    let version = version(&buf, &meta);
    let mut out = serde_json::Map::new();
    let mut shown = |kind: &str, mime: &str, bytes: &[u8]| {
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        out.insert("type".into(), json!(kind));
        out.insert("mimeType".into(), json!(mime));
        out.insert(
            "dataUrl".into(),
            json!(format!("data:{mime};base64,{data}")),
        );
    };
    if view == View::Download {
        let mime = image
            .or(audio)
            .or(pdf)
            .unwrap_or("application/octet-stream");
        shown("download", mime, &buf);
    } else if let Some(m) = image.filter(|_| ext != "svg") {
        match (view == View::Preview).then(|| preview(fs, &buf)) {
            Some(Ok((small, mime))) => shown("image", mime, &small),
            failed => {
                if let Some(Err(err)) = failed {
                    tracing::warn!(%err, "An image is shown without its smaller copy");
                }
                shown("image", m, &buf);
            }
        }
    } else if let Some(m) = audio {
        shown("audio", m, &buf);
    } else if let Some(m) = pdf {
        shown("pdf", m, &buf);
    } else if buf[..buf.len().min(8192)].contains(&0) {
        out.insert("type".into(), json!("binary"));
    } else {
        out.insert("type".into(), json!("text"));
        out.insert("content".into(), json!(String::from_utf8_lossy(&buf)));
    }
    out.insert("path".into(), json!(resolved));
    out.insert("version".into(), json!(version));
    out.insert("size".into(), json!(meta.len()));
    out.insert("modifiedAt".into(), json!(modified_at(&meta)));
    // `{ type, path, … }` key order as Node spreads it.
    let ordered: serde_json::Map<String, Value> = [
        "type",
        "path",
        "content",
        "mimeType",
        "dataUrl",
        "version",
        "size",
        "modifiedAt",
    ]
    .iter()
    .filter_map(|k| out.get(*k).map(|v| ((*k).to_owned(), v.clone())))
    .collect();
    Ok(Ok(Value::Object(ordered)))
}

/// `readSessionFile` for a turn's attached files: the result, or the
/// `SessionFileError` (or I/O) message `buildAttachedFilesContext` shows.
pub(crate) fn read_attachment(fs: &WorkspaceFs, path: &str) -> Result<Value, String> {
    match read_session_file(fs, path, View::Full) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.2),
        Err(f) => Err(f.to_string()),
    }
}

fn with_etag(body: Value) -> Response {
    let tag = body
        .get("version")
        .and_then(Value::as_str)
        .map(|v| format!("\"{v}\""));
    let mut res = Reply::ok(body).into_response();
    if let Some(v) = tag.and_then(|t| HeaderValue::from_str(&t).ok()) {
        res.headers_mut().insert("etag", v);
    }
    res
}

/// Check a Markdown file reference without reading the file or listing a directory.
fn session_file_readable(fs: &WorkspaceFs, path: &str) -> bool {
    use rustix::fs::Access;

    let Ok(path) = resolve_in(fs, path) else {
        return false;
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return false;
    };
    let access = if meta.is_dir() {
        Access::READ_OK | Access::EXEC_OK
    } else if meta.is_file() {
        Access::READ_OK
    } else {
        return false;
    };
    rustix::fs::access(path.as_str(), access).is_ok()
}

/// `GET /api/sessions/{id}/files/access?path`.
pub(crate) async fn check_file_access(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    done(
        async {
            user_of(&p)?;
            let s = find_scoped(state.db()?, &p, &id)
                .await?
                .ok_or_else(not_found)?;
            let Some(path) = q.get("path").filter(|p| !p.is_empty()) else {
                return Err(reply(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing required query param: path" }),
                ));
            };
            let fs = products::file_access(&state, &p, &s).await?;
            Ok(Reply::ok(
                json!({ "readable": session_file_readable(&fs, path) }),
            ))
        }
        .await,
    )
}

/// `GET /api/sessions/{id}/files?path`.
pub(crate) async fn read_file(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Response, Failure> {
    let q = query_map(raw.as_deref());
    let r: Out<Response> = async {
        user_of(&p)?;
        let s = find_scoped(state.db()?, &p, &id)
            .await?
            .ok_or_else(not_found)?;
        if q.get("view").is_some_and(|view| view == "touched") {
            let fs = products::file_access(&state, &p, &s).await?;
            let list = products::list(&state, &fs, &id, &q, false).await?;
            return Ok(Reply::ok(list).into_response());
        }
        let Some(path) = q.get("path").filter(|p| !p.is_empty()) else {
            return Err(reply(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Missing required query param: path" }),
            ));
        };
        let fs = products::file_access(&state, &p, &s).await?;
        let view = match q.get("view").map(String::as_str) {
            Some("preview") => View::Preview,
            Some("download") => View::Download,
            _ => View::Full,
        };
        match read_session_file(&fs, path, view)? {
            Ok(body) => Ok(with_etag(body)),
            Err(e) => Err(e.refusal(true)),
        }
    }
    .await;
    respond(r)
}

fn respond(r: Out<Response>) -> Result<Response, Failure> {
    match r {
        Ok(res) => Ok(res),
        Err(refusal) => done(Err(refusal)).map(IntoResponse::into_response),
    }
}

/// `PUT /api/sessions/{id}/files`: `writeSessionFile` with its version check.
pub(crate) async fn write_file(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Response, Failure> {
    let q = query_map(raw.as_deref());
    let b = body_object(&bytes)?;
    let body_path = opt_string(&b, "path", (0, usize::MAX))?;
    let base = opt_string(&b, "baseVersion", (0, usize::MAX))?;
    let Some(Value::String(content)) = b.get("content") else {
        return Err(Failure::Validation("body".into()));
    };
    let r: Out<Response> = async {
        user_of(&p)?;
        let s = find_scoped(state.db()?, &p, &id)
            .await?
            .ok_or_else(not_found)?;
        repos_can(&p, "write")?;
        let Some(path) = q
            .get("path")
            .map(String::as_str)
            .or(body_path)
            .filter(|p| !p.is_empty())
        else {
            return Err(reply(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Missing required param: path" }),
            ));
        };
        if is_ssh(session_environment(&state, &p, &s).await?.as_ref()) {
            return Err(remote_unported());
        }
        let fs = session_fs(&state, &p, &s, &[]).await?;
        // A vault template in a write throws (500), like Node.
        octipus_artifacts::repository::assert_no_credential_templates(
            [path, content.as_str()],
            None,
        )
        .map_err(|e| Failure::internal(e.to_string()))?;
        if content.len() as u64 > MAX_FILE {
            return Err(FileError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                format!("content exceeds {MAX_FILE} bytes"),
            )
            .refusal(true));
        }
        let resolved = resolve_in(&fs, path).map_err(|e| e.refusal(true))?;
        match std::fs::metadata(&resolved) {
            Ok(meta) if meta.is_dir() => {
                return Err(FileError(
                    StatusCode::BAD_REQUEST,
                    "is_directory",
                    "Path is a directory".into(),
                )
                .refusal(true));
            }
            Ok(meta) => {
                if let Some(base) = base {
                    let current =
                        std::fs::read(&resolved).map_err(|e| Failure::internal(e.to_string()))?;
                    if version(&current, &meta) != base {
                        return Err(FileError(
                            StatusCode::CONFLICT,
                            "stale_version",
                            "File changed since it was loaded; reload before saving".into(),
                        )
                        .refusal(true));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if base.is_some() {
                    return Err(FileError(
                        StatusCode::CONFLICT,
                        "stale_version",
                        "File no longer exists; reload before saving".into(),
                    )
                    .refusal(true));
                }
            }
            Err(e) => return Err(io_error(&e)?.refusal(true)),
        }
        let parent = FsPath::new(&resolved)
            .parent()
            .map(FsPath::to_path_buf)
            .unwrap_or_default();
        std::fs::create_dir_all(&parent)
            .and_then(|()| std::fs::write(&resolved, content.as_bytes()))
            .map_err(|e| Failure::internal(e.to_string()))?;
        let meta = std::fs::metadata(&resolved).map_err(|e| Failure::internal(e.to_string()))?;
        Ok(with_etag(json!({
            "path": resolved,
            "version": version(content.as_bytes(), &meta),
            "size": meta.len(),
            "modifiedAt": modified_at(&meta),
        })))
    }
    .await;
    respond(r)
}

/// `runGit(cwd, args)`: `(ok, stdout)`; a missing git is `(false, "")`. The
/// session's agent writes the repository, so nothing its configuration names
/// runs here, and a read changes nothing in it.
pub(crate) async fn git(cwd: &str, args: &[&str]) -> (bool, Vec<u8>) {
    let dir = std::path::PathBuf::from(cwd);
    let run: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let command = tokio::task::spawn_blocking(move || {
        let run: Vec<&str> = run.iter().map(String::as_str).collect();
        octipus_agent::repo_git::command(&dir, &run)
    })
    .await;
    let run = match command {
        Ok(Ok(run)) => run,
        Ok(Err(why)) => {
            tracing::warn!(%why, "git was not run for a file view");
            return (false, vec![]);
        }
        Err(err) => {
            tracing::error!(%err, "git was not run for a file view");
            return (false, vec![]);
        }
    };
    // What git works with lasts until it ended.
    let octipus_agent::repo_git::Run { command, guard } = run;
    let run = tokio::process::Command::from(command)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(std::time::Duration::from_secs(10), run).await {
        Ok(Ok(out)) => (out.status.success(), out.stdout),
        _ => (false, vec![]),
    };
    drop(guard);
    out
}

/// `repoRootFor(root)`: the root only when it is the repository's top level,
/// and all of that repository lies where `fs` allows.
async fn repo_root(fs: &WorkspaceFs, root: &str) -> Option<String> {
    if !FsPath::new(root).exists() {
        return None;
    }
    let (fs, dir) = (fs.clone(), root.to_owned());
    let found = tokio::task::spawn_blocking(move || {
        octipus_tools::git::repository::contained(&fs, &dir, false)
    })
    .await
    .map_err(|e| e.to_string())
    .flatten()
    .inspect_err(|why| tracing::warn!(%why, "No changes are read from this repository"))
    .ok()??;
    let real_root = std::fs::canonicalize(root).ok()?;
    found
        .top
        .filter(|top| real_root == FsPath::new(top.as_str()))
}

fn porcelain_status(xy: &str) -> &'static str {
    if xy == "??" {
        "untracked"
    } else if xy.contains('R') {
        "renamed"
    } else if xy.contains('D') {
        "deleted"
    } else if xy.contains('A') {
        "added"
    } else {
        "modified"
    }
}

/// The session's file root for the Changes tab, or the refusal.
async fn changes_root(state: &AppState, p: &Principal, id: &str) -> Out<(Session, WorkspaceFs)> {
    let user = user_of(p)?.id.clone();
    let s = find_scoped(state.db()?, p, id)
        .await?
        .ok_or_else(not_found)?;
    if may_act(Some(&s), &user) && is_ssh(session_environment(state, p, &s).await?.as_ref()) {
        return Err(remote_unported());
    }
    let fs = session_fs(state, p, &s, &[]).await?;
    Ok((s, fs))
}

/// `getWorkspaceChanges(root)` for the root of `fs`.
async fn workspace_changes(fs: &WorkspaceFs) -> Value {
    let Some(repo) = repo_root(fs, &fs.root).await else {
        return json!({ "isGitRepo": false, "changes": [] });
    };
    let (ok, out) = git(&repo, &["status", "--porcelain", "-z", "--no-renames"]).await;
    if !ok {
        tracing::warn!("git status failed for workspace changes");
        return json!({ "isGitRepo": true, "changes": [] });
    }
    let text = String::from_utf8_lossy(&out);
    let changes: Vec<Value> = text
        .split('\0')
        .filter(|e| e.len() > 3)
        .take(MAX_CHANGES)
        .map(|e| json!({ "path": &e[3..], "status": porcelain_status(&e[..2]) }))
        .collect();
    let mut res = json!({ "isGitRepo": true, "changes": changes });
    let (ok, head) = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).await;
    let name = String::from_utf8_lossy(&head).trim().to_owned();
    if ok && !name.is_empty() && name != "HEAD" {
        res["branch"] = json!(name);
    }
    res
}

/// `GET /api/sessions/{id}/changes`: `getWorkspaceChanges`.
pub(crate) async fn changes(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    done(
        async {
            if q.get("view").is_some_and(|view| view == "session") {
                user_of(&p)?;
                let session = find_scoped(state.db()?, &p, &id)
                    .await?
                    .ok_or_else(not_found)?;
                let fs = products::file_access(&state, &p, &session).await?;
                return Ok(Reply::ok(products::list(&state, &fs, &id, &q, true).await?));
            }
            let (_, fs) = changes_root(&state, &p, &id).await?;
            Ok(Reply::ok(workspace_changes(&fs).await))
        }
        .await,
    )
}

/// `capText`: at most `MAX_DIFF` bytes, cut on a character boundary.
fn cap(text: &str) -> (&str, bool) {
    if text.len() <= MAX_DIFF {
        return (text, false);
    }
    let mut end = MAX_DIFF;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// `getWorkspaceChangeDiff(root, absPath)`.
async fn workspace_change_diff(fs: &WorkspaceFs, abs: &str) -> Result<Value, Failure> {
    let repo = repo_root(fs, &fs.root).await;
    let rel = relative(repo.as_deref().unwrap_or(&fs.root), abs);
    let on_disk = FsPath::new(abs).exists();
    let modified = if on_disk {
        match std::fs::read(abs) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(Failure::internal(e.to_string())),
        }
    } else {
        String::new()
    };
    let (mut original, mut in_head, mut show_truncated) = (String::new(), false, false);
    if let Some(repo) = &repo {
        in_head = git(repo, &["cat-file", "-e", &format!("HEAD:{rel}")])
            .await
            .0;
        if in_head {
            let (ok, out) = git(repo, &["cat-file", "--filters", &format!("HEAD:{rel}")]).await;
            if ok && out.len() <= 8 * 1024 * 1024 {
                original = String::from_utf8_lossy(&out).into_owned();
            } else {
                show_truncated = true;
            }
        }
    }
    let status = if !in_head && on_disk {
        "added"
    } else if in_head && !on_disk {
        "deleted"
    } else {
        "modified"
    };
    let (o, ot) = cap(&original);
    let (m, mt) = cap(&modified);
    Ok(json!({
        "path": rel, "status": status, "original": o, "modified": m, "truncated": ot || mt || show_truncated,
    }))
}

/// `GET /api/sessions/{id}/changes/diff?path`: `getWorkspaceChangeDiff`.
pub(crate) async fn change_diff(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    done(
        async {
            user_of(&p)?;
            let session = find_scoped(state.db()?, &p, &id)
                .await?
                .ok_or_else(not_found)?;
            let Some(path) = q.get("path").filter(|p| !p.is_empty()) else {
                return Err(reply(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing required query param: path" }),
                ));
            };
            if q.get("view").is_some_and(|view| view == "session") {
                let fs = products::file_access(&state, &p, &session).await?;
                let evidence = q
                    .get("evidence")
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(not_found)?;
                return Ok(Reply::ok(
                    products::diff(&state, &fs, &id, path, evidence).await?,
                ));
            }
            let (_, fs) = changes_root(&state, &p, &id).await?;
            let abs = fs.resolve(path).map_err(|_| {
                reply(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": fs.refusal_message(path) }),
                )
            })?;
            Ok(Reply::ok(workspace_change_diff(&fs, &abs).await?))
        }
        .await,
    )
}

/// The gateway's `/changes [path]` (src/core/gateway/commands.ts): the
/// session's own root when the caller may chat in it, else the root of the
/// connection's workspace (`WorkspaceFS.forPrincipal`).
///
/// # Errors
/// What Node's handler would throw; the command answers
/// `Failed to read changes: <message>`.
pub(crate) async fn changes_command(
    state: &AppState,
    user: &str,
    session: Option<&str>,
    workspace: Option<&str>,
    path: &str,
) -> Result<String, String> {
    let e = |e: Failure| e.to_string();
    let db = state.db().map_err(e)?;
    let principal = |workspace| Principal {
        user: Some(crate::pipeline::User {
            id: user.to_owned(),
            username: user.to_owned(),
            is_admin: false,
            scopes: vec![],
            credential: crate::pipeline::Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace,
    };
    let row: Option<(String, String, Option<String>)> =
        match session.filter(|s| crate::pipeline::workspace::is_uuid(s)) {
            Some(id) => sqlx::query_as(
                "SELECT user_id::text, kind, workspace_id::text FROM sessions WHERE id = $1::uuid",
            )
            .bind(id)
            .fetch_optional(db)
            .await
            .map_err(|e| e.to_string())?,
            None => None,
        };
    let fs = match (session, row) {
        // `canActInSession(session, user, 'chat')`: the owner, never a room.
        (Some(id), Some((owner, kind, ws))) if owner == user && kind != "room" => {
            let ws = crate::pipeline::workspace::workspace_named(db, user, ws.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            match changes_root(state, &principal(ws), id).await {
                Ok((_, fs)) => fs,
                Err(r) => return Err(refusal_text(r)),
            }
        }
        _ => {
            let config = super::super::tools::workspace_config(
                &state
                    .native
                    .as_ref()
                    .ok_or("no database")?
                    .settings()
                    .current()
                    .await
                    .ok_or("no settings snapshot")?
                    .service,
            );
            match workspace.filter(|w| !w.is_empty()) {
                Some(ws) if is_shared_workspace(db, Some(ws)).await.map_err(e)? => {
                    WorkspaceFs::for_space(&config, ws, None)?
                }
                ws => {
                    let paths = crate::repo_graph::WorkspacePaths {
                        root: config.root_path.clone(),
                        additional: vec![],
                    };
                    let root = crate::repo_graph::personal_files_root(db, &paths, user, ws)
                        .await
                        .map_err(e)?;
                    WorkspaceFs::with_root(&root, &[])
                }
            }
        }
    };
    // `rawArgs`, not the first token: a path may hold a space.
    let path = crate::pipeline::js_trim(path);
    if !path.is_empty() {
        let Ok(abs) = fs.resolve(path) else {
            return Ok(format!("Invalid path: {}", fs.refusal_message(path)));
        };
        let diff = workspace_change_diff(&fs, &abs).await.map_err(e)?;
        let s = |k: &str| diff[k].as_str().unwrap_or_default();
        let d = octipus_tools::diff::compute_line_diff(s("original"), s("modified"));
        if crate::pipeline::js_trim(&d.patch).is_empty() {
            return Ok(format!("No changes in {}.", s("path")));
        }
        let trunc = if diff["truncated"] == true {
            "\n… (file truncated before diff)"
        } else {
            ""
        };
        return Ok(format!(
            "{}  (+{} −{})\n{}{trunc}",
            s("path"),
            d.added,
            d.removed,
            d.patch
        ));
    }
    let result = workspace_changes(&fs).await;
    if result["isGitRepo"] != true {
        return Ok("Not a git repository — no changes to show.".into());
    }
    let changes = result["changes"].as_array().cloned().unwrap_or_default();
    if changes.is_empty() {
        return Ok("No changes in the workspace.".into());
    }
    let lines: Vec<String> = changes
        .iter()
        .map(|c| {
            let label = match c["status"].as_str() {
                Some("added") => "A ",
                Some("modified") => "M ",
                Some("deleted") => "D ",
                Some("renamed") => "R ",
                Some("untracked") => "??",
                _ => "  ",
            };
            format!("  {label} {}", c["path"].as_str().unwrap_or_default())
        })
        .collect();
    let head = match result["branch"].as_str() {
        Some(b) if !b.is_empty() => format!("Changes on {b}:"),
        _ => "Changes:".to_owned(),
    };
    Ok(format!(
        "{head}\n{}\n\nRun /changes <path> to see a file's diff.",
        lines.join("\n")
    ))
}

/// The message of a refusal, as the error Node's handler would throw.
fn refusal_text(r: Refusal) -> String {
    match r {
        Refusal::Space(_, m) => m,
        Refusal::Reply(reply) => reply.body()["error"]
            .as_str()
            .unwrap_or("Session not found")
            .to_owned(),
        Refusal::Fail(f) => f.to_string(),
    }
}

/// One file part of a `multipart/form-data` body: `(name, filename, type, bytes)`.
type Part = (String, String, String, Vec<u8>);

/// The parts of a `multipart/form-data` body (`None`: not one).
// ponytail: a minimal parser for the browser's FormData shape (quoted
// `name`/`filename`, CRLF framing); no transfer encodings, no nesting.
fn multipart(headers: &HeaderMap, body: &[u8]) -> Option<Vec<Part>> {
    let ct = headers.get("content-type")?.to_str().ok()?;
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
        let data = body[head_end + 4..next].to_vec();
        let attr = |key: &str| {
            head.split(['\r', '\n', ';']).find_map(|h| {
                h.trim()
                    .strip_prefix(&format!("{key}=\""))
                    .map(|v| v.trim_end_matches('"').to_owned())
            })
        };
        let ctype = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-type")
                    .then(|| v.trim().to_owned())
            })
            .unwrap_or_default();
        if let (Some(name), Some(file)) = (attr("name"), attr("filename")) {
            parts.push((name, file, ctype, data));
        } else if attr("name").is_some() {
            parts.push((
                attr("name").unwrap_or_default(),
                String::new(),
                "\0text".into(),
                data,
            ));
        }
        at = next + 2 + delim.len();
    }
}

/// `POST /api/sessions/{id}/attachments`: `storeChatUploads`.
pub(crate) async fn attachments(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let parts = multipart(&headers, &bytes).ok_or_else(|| Failure::Validation("body".into()))?;
    let files: Vec<&Part> = parts.iter().filter(|p| p.0 == "files").collect();
    if files.is_empty() || files.iter().any(|f| f.2 == "\0text") {
        return Err(Failure::Validation("body".into()));
    }
    done(
        async {
            let user = user_of(&p)?.id.clone();
            let s = find_scoped(state.db()?, &p, &id)
                .await?
                .ok_or_else(not_found)?;
            repos_can(&p, "write")?;
            let ssh = is_ssh(session_environment(&state, &p, &s).await?.as_ref());
            if ssh && !may_act(Some(&s), &user) {
                return Err(reply(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "Remote attachments require the session owner" }),
                ));
            }
            if ssh {
                // ponytail: `WorkspaceFS.forRequest(principal)` stores remote
                // sessions' uploads in the owner's workspace; not ported.
                return Err(remote_unported());
            }
            let fs = session_fs(&state, &p, &s, &[]).await?;
            let invalid = |m: &str| reply(StatusCode::BAD_REQUEST, json!({ "error": m }));
            if files.len() > 10 {
                return Err(invalid("Attach between 1 and 10 files."));
            }
            if files
                .iter()
                .any(|f| f.3.is_empty() || f.3.len() > MAX_UPLOAD)
            {
                return Err(invalid(
                    "Each attachment must contain data and be no larger than 10 MiB.",
                ));
            }
            fs.ensure_root()
                .map_err(|e| Failure::internal(e.to_string()))?;
            crate::project_folder::ignore_attachments(&fs)
                .map_err(|e| Failure::internal(e.to_string()))?;
            let mut uploaded = vec![];
            for (_, file, ctype, data) in files {
                let raw = if file.is_empty() {
                    "attachment"
                } else {
                    file.as_str()
                };
                let clean: Vec<u16> = raw
                    .encode_utf16()
                    .map(|c| match char::from_u32(u32::from(c)) {
                        Some(ch) if ch.is_ascii_alphanumeric() || "._-".contains(ch) => c,
                        _ => u16::from(b'_'),
                    })
                    .collect();
                let name = String::from_utf16_lossy(&clean[clean.len().saturating_sub(120)..]);
                let path = format!(
                    "{}/{}/{name}",
                    crate::project_folder::uploads_of(s.id()),
                    uuid::Uuid::new_v4()
                );
                let target = fs
                    .resolve(&path)
                    .map_err(|_| invalid(&fs.refusal_message(&path)))?;
                let write = || -> std::io::Result<()> {
                    use std::io::Write;
                    if let Some(dir) = FsPath::new(&target).parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&target)?
                        .write_all(data)
                };
                write().map_err(|e| Failure::internal(e.to_string()))?;
                uploaded.push(
                    json!({ "path": path, "name": name, "mimeType": ctype, "size": data.len() }),
                );
            }
            Ok(Reply::ok(json!({ "uploaded": uploaded })))
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_reads_browser_form_data() {
        let mut h = HeaderMap::new();
        h.insert(
            "content-type",
            HeaderValue::from_static("multipart/form-data; boundary=XX"),
        );
        let body = b"--XX\r\nContent-Disposition: form-data; name=\"files\"; filename=\"a b.txt\"\r\nContent-Type: text/plain\r\n\r\nhi\r\n--XX--\r\n";
        let parts = multipart(&h, body).unwrap_or_default();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].1, "a b.txt");
        assert_eq!(parts[0].2, "text/plain");
        assert_eq!(parts[0].3, b"hi");
        assert!(multipart(&HeaderMap::new(), body).is_none());
    }

    #[test]
    fn porcelain_and_caps() {
        assert_eq!(porcelain_status("??"), "untracked");
        assert_eq!(porcelain_status(" D"), "deleted");
        assert_eq!(porcelain_status("M "), "modified");
        let long = "é".repeat(MAX_DIFF);
        let (c, t) = cap(&long);
        assert!(t && c.len() <= MAX_DIFF);
        assert_eq!(ext_of("/a/b.PNG"), "png");
        assert_eq!(ext_of("/a/.env"), "");
    }
}
