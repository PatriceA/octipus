//! `/api/scan-folders` (`scanFolderRoutes` of src/api/routes/scan-folders.ts)
//! over `ScanFolderRepo` (src/db/repositories/scan-folders.ts), the path
//! check (src/core/scan-folders/paths.ts) and the sweep
//! (src/core/scan-folders/sweep.ts), which files settled files through
//! [`super::documents::ingest`]. [`sweep_due`] is the cron tick's sweep.

use std::collections::HashSet;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, delete, get, patch, post};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgPool};

use super::documents::{IngestInput, ingest, max_document_size};
use super::notes::{body_object, rows, utf16_len};
use super::sessions::repos_can;
use super::spaces::{Out, Refusal, done, refuse};
use crate::pipeline::workspace::{is_uuid, workspace_named};
use crate::pipeline::{Credential, Failure, Principal, Reply, User, Workspace};
use crate::{AppState, NativeRoute};

/// A file changed more recently than this is still being written.
const SETTLE_MS: f64 = 30_000.0;
const FILES_PER_TICK: usize = 50;
const ENTRIES_PER_TICK: usize = 2_000;
const FOLDERS_PER_TICK: i64 = 50;

/// System directories a scan folder may not be in or contain.
const SYSTEM_ROOTS: [&str; 24] = [
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/root",
    "/bin",
    "/sbin",
    "/usr",
    "/lib",
    "/lib64",
    "/opt",
    "/var/lib",
    "/var/log",
    "/var/run",
    "/var/spool",
    "/run",
    "/snap",
    "/System",
    "/Library",
    "/Applications",
    "/private/etc",
    "/private/var/db",
    "/private/var/log",
];

/// The `scan-folders` tag's routes, for the native table.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("scan-folders"),
    };
    vec![
        (r("GET", "/api/scan-folders"), get(list)),
        (r("GET", "/api/scan-folders/"), get(list)),
        (r("POST", "/api/scan-folders"), post(create)),
        (r("POST", "/api/scan-folders/"), post(create)),
        (r("PATCH", "/api/scan-folders/{id}"), patch(update)),
        (r("DELETE", "/api/scan-folders/{id}"), delete(remove)),
        (r("POST", "/api/scan-folders/{id}/scan"), post(scan)),
    ]
}

fn not_authenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

fn not_found() -> Refusal {
    Refusal::Reply(Reply::status(
        StatusCode::NOT_FOUND,
        json!({ "error": "Scan folder not found" }),
    ))
}

fn status(code: StatusCode, message: &str) -> Refusal {
    Refusal::Reply(Reply::status(code, json!({ "error": message })))
}

/// `params: t.Object({ id: t.String({ maxLength: 64 }) })`.
fn id_param(id: &str) -> Result<(), Failure> {
    if utf16_len(id) <= 64 {
        Ok(())
    } else {
        Err(Failure::Validation("params".into()))
    }
}

/// A folder row aliased `f`, as `view(f)` shows it.
const VIEW: &str = r#"json_build_object('id', f.id, 'workspaceId', f.workspace_id, 'label', f.label,
    'path', f.path, 'enabled', f.enabled, 'defaultProtectionLevel', f.default_protection_level,
    'lastScanAt', to_char(f.last_scan_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'lastError', f.last_error, 'filed', f.filed,
    'createdAt', to_char(f.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// `scope.shared(scanFolders)`: `$1` user, `$2` workspace.
fn scope_sql(p: &Principal) -> &'static str {
    match &p.workspace {
        Some(Workspace::Shared { role, .. }) if role == "guest" => {
            "f.workspace_id = $2::uuid AND FALSE AND $1::text IS NOT NULL"
        }
        Some(Workspace::Shared { .. }) => "f.workspace_id = $2::uuid AND $1::text IS NOT NULL",
        _ => {
            "f.user_id = $1::uuid
             AND ($2::uuid IS NULL OR f.workspace_id = $2::uuid OR f.workspace_id IS NULL)
             AND (f.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = f.workspace_id AND pw.kind = 'personal'))"
        }
    }
}

fn binds(p: &Principal) -> (&str, Option<&str>) {
    let user = p.user.as_ref().map_or("", |u| u.id.as_str());
    let ws = match &p.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.as_str()),
        None => None,
    };
    (user, ws)
}

/// `assertManage()`: an admin who may write in the scope.
fn assert_manage(p: &Principal) -> Out<()> {
    if !p.is_admin() {
        return refuse("forbidden_role", "Only an admin can set up scan folders");
    }
    repos_can(p, "write")
}

fn view(text: Option<String>) -> Result<Option<Value>, Failure> {
    Ok(match text {
        Some(t) => rows(&[t])?.pop(),
        None => None,
    })
}

fn refused(err: &sqlx::Error) -> Refusal {
    let database = err.as_database_error();
    if database.is_some_and(sqlx::error::DatabaseError::is_unique_violation) {
        return status(StatusCode::CONFLICT, "This folder is already set up");
    }
    tracing::error!(%err, "scan-folders: request failed");
    status(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The scan folder could not be changed",
    )
}

// ── body ─────────────────────────────────────────────────────────────────

#[allow(clippy::option_option)]
struct Write {
    path: Option<String>,
    label: Option<String>,
    enabled: Option<bool>,
    /// `Some(None)`: an explicit `null`.
    level: Option<Option<i64>>,
}

fn write_body(b: &Map<String, Value>, path_required: bool) -> Result<Write, Failure> {
    let invalid = || Failure::Validation("body".into());
    let path = match b.get("path") {
        None if !path_required => None,
        Some(Value::String(s)) if (1..=1000).contains(&utf16_len(s)) => Some(s.clone()),
        _ => return Err(invalid()),
    };
    let label = match b.get("label") {
        None => None,
        Some(Value::String(s)) if utf16_len(s) <= 100 => Some(s.clone()),
        _ => return Err(invalid()),
    };
    let enabled = match b.get("enabled") {
        None => None,
        Some(Value::Bool(v)) => Some(*v),
        _ => return Err(invalid()),
    };
    let level = match b.get("defaultProtectionLevel") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => match v.as_f64() {
            #[allow(clippy::cast_possible_truncation)]
            Some(n) if n.fract() == 0.0 && (1.0..=4.0).contains(&n) => Some(Some(n as i64)),
            _ => return Err(invalid()),
        },
    };
    Ok(Write {
        path,
        label,
        enabled,
        level,
    })
}

/// `label.trim().slice(0, 100)`.
fn clip_label(label: &str) -> String {
    let t = js::trim(label);
    t[..js::utf16_to_byte(t, 100)].to_owned()
}

// ── paths (src/core/scan-folders/paths.ts) ───────────────────────────────

/// `inner` is `outer` or inside it.
fn within(inner: &FsPath, outer: &FsPath) -> bool {
    inner.starts_with(outer)
}

/// A path as the file system sees it: links resolved when it exists.
fn real(p: &str, home: &str) -> PathBuf {
    let expanded = if p == "~" {
        PathBuf::from(home)
    } else if let Some(rest) = p.strip_prefix("~/") {
        FsPath::new(home).join(rest)
    } else {
        PathBuf::from(p)
    };
    let resolved = std::path::absolute(&expanded).unwrap_or(expanded);
    std::fs::canonicalize(&resolved).unwrap_or(resolved)
}

/// `protectedRoots()`: the workspace, the documents, the database's data,
/// `~/.octipus` and this process's directory.
async fn protected_roots(state: &AppState, home: &str) -> Vec<PathBuf> {
    let mut roots = vec![];
    if let Some(snap) = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    } {
        for key in ["workspace.rootPath", "workspace.documentsPath"] {
            if let Some(v) = snap
                .service
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                roots.push(v.to_owned());
            }
        }
    }
    if let Some(d) = std::env::var("DATA_DIR").ok().filter(|s| !s.is_empty()) {
        roots.push(d);
    }
    roots.push(format!("{home}/.octipus"));
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.to_string_lossy().into_owned());
    }
    roots.iter().map(|r| real(r, home)).collect()
}

/// `checkFolderPath`: the resolved directory, or why it cannot be one.
async fn check_folder_path(state: &AppState, input: &str) -> Result<String, String> {
    let raw = js::trim(input);
    if raw.is_empty() || !raw.starts_with('/') {
        return Err("The path must be absolute".into());
    }
    let Ok(path) = std::fs::canonicalize(raw) else {
        return Err("The directory does not exist".into());
    };
    if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
        return Err("The path is not a directory".into());
    }
    if path == FsPath::new("/") {
        return Err("The root directory cannot be a scan folder".into());
    }
    let home = std::env::var("HOME").unwrap_or_default();
    for root in SYSTEM_ROOTS {
        if within(&path, FsPath::new(root)) || within(&path, &real(root, &home)) {
            return Err(format!(
                "A system directory ({root}) cannot be a scan folder"
            ));
        }
    }
    let hidden = path.components().any(|c| match c {
        Component::Normal(part) => part.to_string_lossy().starts_with('.'),
        _ => false,
    });
    if hidden {
        return Err(
            "A hidden directory, or one inside a hidden directory, cannot be a scan folder".into(),
        );
    }
    for root in protected_roots(state, &home).await {
        if within(&path, &root) || within(&root, &path) {
            return Err("A scan folder cannot be inside Octipus's own data, or contain it".into());
        }
    }
    let access = rustix::fs::Access::READ_OK | rustix::fs::Access::WRITE_OK;
    if rustix::fs::access(&path, access).is_err() {
        return Err("Octipus needs to read the directory and remove filed files from it".into());
    }
    Ok(path.to_string_lossy().into_owned())
}

// ── routes ───────────────────────────────────────────────────────────────

/// `GET /api/scan-folders`: the scope's folders by label.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if p.user.is_none() {
        return Ok(not_authenticated());
    }
    done(
        async {
            assert_manage(&p)?;
            let (user, ws) = binds(&p);
            let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {VIEW} FROM scan_folders f WHERE {} ORDER BY f.label",
                scope_sql(&p)
            )))
            .bind(user)
            .bind(ws)
            .fetch_all(state.db()?)
            .await?;
            Ok(Reply::ok(Value::Array(rows(&texts)?)))
        }
        .await,
    )
}

/// `POST /api/scan-folders`: 201 with the new folder.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = write_body(&body_object(&bytes)?, true)?;
    if p.user.is_none() {
        return Ok(not_authenticated());
    }
    done(
        async {
            assert_manage(&p)?;
            let path = check_folder_path(&state, body.path.as_deref().unwrap_or_default())
                .await
                .map_err(|m| status(StatusCode::BAD_REQUEST, &m))?;
            let label = body
                .label
                .as_deref()
                .map(clip_label)
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| path.clone());
            let (user, ws) = binds(&p);
            let text: String = sqlx::query_scalar(AssertSqlSafe(format!(
                "INSERT INTO scan_folders AS f (user_id, workspace_id, label, path, enabled, default_protection_level)
                 VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::smallint) RETURNING {VIEW}"
            )))
            .bind(user)
            .bind(ws)
            .bind(label)
            .bind(&path)
            .bind(body.enabled.unwrap_or(true))
            .bind(body.level.flatten())
            .fetch_one(state.db()?)
            .await
            .map_err(|e| refused(&e))?;
            let v = view(Some(text))?.unwrap_or(Value::Null);
            Ok(Reply::status(StatusCode::CREATED, v))
        }
        .await,
    )
}

/// `PATCH /api/scan-folders/{id}`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    id_param(&id)?;
    let body = write_body(&body_object(&bytes)?, false)?;
    if p.user.is_none() {
        return Ok(not_authenticated());
    }
    done(
        async {
            assert_manage(&p)?;
            let path = match &body.path {
                Some(raw) => Some(
                    check_folder_path(&state, raw)
                        .await
                        .map_err(|m| status(StatusCode::BAD_REQUEST, &m))?,
                ),
                None => None,
            };
            if !is_uuid(&id) {
                return Err(not_found());
            }
            let label = body.label.as_deref().map(|l| {
                let c = clip_label(l);
                if c.is_empty() { "Scan folder".to_owned() } else { c }
            });
            let (user, ws) = binds(&p);
            let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "UPDATE scan_folders f SET
                   path = COALESCE($4, f.path),
                   last_error = CASE WHEN $4::text IS NULL THEN f.last_error ELSE NULL END,
                   label = COALESCE($5, f.label),
                   enabled = COALESCE($6, f.enabled),
                   default_protection_level = CASE WHEN $7 THEN $8::smallint ELSE f.default_protection_level END,
                   updated_at = now()
                 WHERE f.id = $3::uuid AND {} RETURNING {VIEW}",
                scope_sql(&p)
            )))
            .bind(user)
            .bind(ws)
            .bind(&id)
            .bind(path)
            .bind(label)
            .bind(body.enabled)
            .bind(body.level.is_some())
            .bind(body.level.flatten())
            .fetch_optional(state.db()?)
            .await
            .map_err(|e| refused(&e))?;
            match view(text)? {
                Some(v) => Ok(Reply::ok(v)),
                None => Err(not_found()),
            }
        }
        .await,
    )
}

/// `DELETE /api/scan-folders/{id}`.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    id_param(&id)?;
    if p.user.is_none() {
        return Ok(not_authenticated());
    }
    done(
        async {
            assert_manage(&p)?;
            if !is_uuid(&id) {
                return Err(not_found());
            }
            let (user, ws) = binds(&p);
            let gone = sqlx::query(AssertSqlSafe(format!(
                "DELETE FROM scan_folders f WHERE f.id = $3::uuid AND {}",
                scope_sql(&p)
            )))
            .bind(user)
            .bind(ws)
            .bind(&id)
            .execute(state.db()?)
            .await?;
            if gone.rows_affected() == 0 {
                return Err(not_found());
            }
            Ok(Reply::ok(json!({ "deleted": true })))
        }
        .await,
    )
}

/// `POST /api/scan-folders/{id}/scan`: file what has settled now.
pub(crate) async fn scan(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    id_param(&id)?;
    if p.user.is_none() {
        return Ok(not_authenticated());
    }
    done(
        async {
            assert_manage(&p)?;
            if !is_uuid(&id) {
                return Err(not_found());
            }
            let (user, ws) = binds(&p);
            let folder: Option<FolderRow> = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT {FOLDER_COLS} FROM scan_folders f WHERE f.id = $3::uuid AND {} LIMIT 1",
                scope_sql(&p)
            )))
            .bind(user)
            .bind(ws)
            .bind(&id)
            .fetch_optional(state.db()?)
            .await?;
            let Some(folder) = folder.map(Folder::from) else {
                return Err(not_found());
            };
            if !folder.enabled {
                return Err(status(StatusCode::CONFLICT, "The scan folder is disabled"));
            }
            match scan_once(&state, &folder).await? {
                Some(result) => Ok(Reply::ok(result)),
                None => Err(status(
                    StatusCode::CONFLICT,
                    "A scan of this folder is already running",
                )),
            }
        }
        .await,
    )
}

// ── the sweep ────────────────────────────────────────────────────────────

const FOLDER_COLS: &str = "f.id::text, f.user_id::text, f.workspace_id::text, f.label, f.path,
    f.enabled, f.default_protection_level::int8";

type FolderRow = (
    String,
    String,
    Option<String>,
    String,
    String,
    bool,
    Option<i64>,
);

struct Folder {
    id: String,
    user_id: String,
    workspace_id: Option<String>,
    label: String,
    path: String,
    enabled: bool,
    default_protection_level: Option<i64>,
}

impl From<FolderRow> for Folder {
    fn from(
        (id, user_id, workspace_id, label, path, enabled, default_protection_level): FolderRow,
    ) -> Self {
        Self {
            id,
            user_id,
            workspace_id,
            label,
            path,
            enabled,
            default_protection_level,
        }
    }
}

/// Folders scanned in this process right now.
static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// The folders of `workspace` this process scans right now.
///
/// # Errors
/// The query failed.
pub(crate) async fn scanning(
    c: &mut sqlx::PgConnection,
    workspace: &str,
) -> Result<i64, sqlx::Error> {
    let running: Vec<String> = RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .cloned()
        .collect();
    sqlx::query_scalar(
        "SELECT count(*) FROM scan_folders WHERE workspace_id = $1::uuid AND id::text = ANY($2)",
    )
    .bind(workspace)
    .bind(running)
    .fetch_one(c)
    .await
}

const DELETING: &str = "The workspace of this folder is being deleted";

/// Hold the folder's workspace: until the transaction ends nobody can agree to
/// its deletion. An error when that has happened, or the folder is gone.
async fn hold<'a>(db: &'a PgPool, folder: &Folder) -> Result<sqlx::PgTransaction<'a>, String> {
    let e = |e: sqlx::Error| e.to_string();
    let mut tx = db.begin().await.map_err(e)?;
    let there: Option<Option<String>> = sqlx::query_scalar(
        "SELECT workspace_id::text FROM scan_folders WHERE id = $1::uuid FOR KEY SHARE",
    )
    .bind(&folder.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(e)?;
    let there = match there {
        None => false,
        Some(None) => true,
        Some(Some(ws)) => sqlx::query_scalar::<_, String>(
            "SELECT kind FROM workspaces WHERE id = $1::uuid FOR SHARE",
        )
        .bind(ws)
        .fetch_optional(&mut *tx)
        .await
        .map_err(e)?
        .is_some_and(|kind| kind != "deleting"),
    };
    if there { Ok(tx) } else { Err(DELETING.into()) }
}

/// `scanFolderOnce`: `None` when a scan of the folder is running.
async fn scan_once(state: &AppState, folder: &Folder) -> Result<Option<Value>, Failure> {
    let claimed = RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(folder.id.clone());
    if !claimed {
        return Ok(None);
    }
    let _scanning = Scanning(&folder.id);
    scan_folder(state, folder).await.map(Some)
}

/// A folder in [`RUNNING`], also until a scan that is cancelled ends.
struct Scanning<'a>(&'a str);

impl Drop for Scanning<'_> {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(self.0);
    }
}

/// `isPending`: hidden, or still being written.
fn is_pending(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || name.starts_with('~')
        || name.ends_with('~')
        || [".part", ".tmp", ".crdownload", ".partial", ".download"]
            .iter()
            .any(|e| lower.ends_with(e))
}

/// `mimeTypeOf`.
fn mime_type_of(name: &str) -> &'static str {
    let ext = name
        .trim_start_matches('.')
        .rfind('.')
        .map(|i| name.trim_start_matches('.')[i..].to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        ".pdf" => "application/pdf",
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".tif" | ".tiff" => "image/tiff",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        ".heic" => "image/heic",
        ".txt" => "text/plain",
        ".csv" => "text/csv",
        ".md" => "text/markdown",
        ".xml" => "application/xml",
        ".json" => "application/json",
        ".doc" => "application/msword",
        ".docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".xls" => "application/vnd.ms-excel",
        ".xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ".eml" => "message/rfc822",
        _ => "application/octet-stream",
    }
}

/// `readRegular`: a regular file with one link, opened without following a
/// link or blocking, read up to `max` bytes. Content, device and inode.
fn read_regular(path: &FsPath, max: u64) -> Result<(Vec<u8>, u64, u64), String> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| std::io::Error::from(e).to_string())?;
    let file = std::fs::File::from(fd);
    let info = file.metadata().map_err(|e| e.to_string())?;
    if !info.is_file() {
        return Err("Not a regular file".into());
    }
    if info.nlink() > 1 {
        return Err("A file with more than one link is not filed".into());
    }
    let too_large = || "The file is larger than the document limit".to_owned();
    if info.len() > max {
        return Err(too_large());
    }
    let mut buf = vec![];
    file.take(max + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() as u64 > max {
        return Err(too_large());
    }
    Ok((buf, info.dev(), info.ino()))
}

fn millis(t: std::io::Result<SystemTime>) -> f64 {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// `writerPrincipal` of the folder's author, still an admin.
async fn folder_writer(db: &PgPool, folder: &Folder) -> Result<Option<Principal>, Failure> {
    let user: Option<(String, bool, bool)> = sqlx::query_as(
        "SELECT username, is_admin, is_active FROM users WHERE id = $1::uuid LIMIT 1",
    )
    .bind(&folder.user_id)
    .fetch_optional(db)
    .await?;
    let Some((username, true, true)) = user else {
        return Ok(None);
    };
    let ws = workspace_named(db, &folder.user_id, folder.workspace_id.as_deref()).await?;
    let workspace = match ws {
        None => return Ok(None),
        Some(Workspace::Shared { id, role, archived }) => {
            if Some(&id) != folder.workspace_id.as_ref()
                || archived
                || !matches!(role.as_str(), "owner" | "editor")
            {
                return Ok(None);
            }
            Workspace::Shared { id, role, archived }
        }
        Some(Workspace::Personal { id }) => {
            if folder.workspace_id.as_ref().is_some_and(|w| *w != id) {
                tracing::warn!(
                    user_id = folder.user_id,
                    "A writer is no longer in the workspace their content points at"
                );
                return Ok(None);
            }
            Workspace::Personal { id }
        }
    };
    Ok(Some(Principal {
        user: Some(User {
            id: folder.user_id.clone(),
            username,
            is_admin: false,
            scopes: vec![],
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: Some(workspace),
    }))
}

/// `ScanResult`'s counts.
#[derive(Default)]
struct Counts {
    filed: i64,
    failed: i64,
}

/// `scanFolder`: never fails for the folder's own trouble, which is
/// recorded on it; only the final database write can.
async fn scan_folder(state: &AppState, folder: &Folder) -> Result<Value, Failure> {
    let db = state.db()?;
    let mut n = Counts::default();
    let mut error = match scan_files(state, db, folder, &mut n).await {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(folder_id = folder.id, error = e, "scan folder: scan failed");
            Some(e)
        }
    };
    if let Some(e) = &mut error {
        *e = e[..js::utf16_to_byte(e, 300)].to_owned();
    }
    sqlx::query(
        "UPDATE scan_folders SET last_scan_at = now(), last_error = $2, filed = filed + $3
         WHERE id = $1::uuid",
    )
    .bind(&folder.id)
    .bind(error.as_deref())
    .bind(n.filed)
    .execute(db)
    .await?;
    let mut out = json!({ "filed": n.filed, "failed": n.failed });
    if let Some(e) = error {
        out["error"] = e.into();
    }
    Ok(out)
}

/// The files of one tick. `Ok(Some(error))`: the last file's refusal;
/// `Err`: the folder's.
async fn scan_files(
    state: &AppState,
    db: &PgPool,
    folder: &Folder,
    n: &mut Counts,
) -> Result<Option<String>, String> {
    let dir = FsPath::new(&folder.path);
    if !std::fs::symlink_metadata(dir)
        .map_err(|e| e.to_string())?
        .is_dir()
    {
        return Err("The folder is no longer a directory".into());
    }
    let principal = folder_writer(db, folder)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("The admin who set this folder up can no longer add documents here")?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let max = max_document_size(state).await as u64;
    let now = millis(Ok(SystemTime::now()));
    let mut error = None;
    let (mut handled, mut examined) = (0, 0);
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        examined += 1;
        if handled >= FILES_PER_TICK || examined > ENTRIES_PER_TICK {
            break;
        }
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|t| t.is_file()) || is_pending(&name) {
            continue;
        }
        let path = dir.join(&name);
        let Ok(st) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        #[allow(clippy::cast_precision_loss)]
        let ctime = st.ctime() as f64 * 1000.0 + st.ctime_nsec() as f64 / 1e6;
        if !st.is_file() || now - millis(st.modified()).max(ctime) < SETTLE_MS {
            continue;
        }
        let failed_key = format!("failed:{name}:{}:{}", st.len(), ctime.floor());
        let known: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM scan_folder_files WHERE folder_id = $1::uuid AND key = $2 LIMIT 1",
        )
        .bind(&folder.id)
        .bind(&failed_key)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
        if known.is_some() {
            continue;
        }
        handled += 1;
        drop(hold(db, folder).await?);
        let short = name[..js::utf16_to_byte(&name, 255)].to_owned();
        let mut claim = Claim::default();
        let ctx = Ctx {
            state,
            db,
            folder,
            principal: &principal,
            max,
        };
        let outcome = file_one(&ctx, &path, &name, &mut claim).await;
        let (claimed, document) = (claim.row, claim.document);
        if outcome.as_ref().is_ok_and(|filed| *filed) {
            n.filed += 1;
        }
        if let Err(message) = outcome {
            if let (Some(claim), None) = (&claimed, &document) {
                let _ = sqlx::query("DELETE FROM scan_folder_files WHERE id = $1::uuid")
                    .bind(claim)
                    .execute(db)
                    .await;
            }
            if document.is_none() {
                n.failed += 1;
                let e = format!("A file could not be filed: {message}");
                error = Some(e[..js::utf16_to_byte(&e, 300)].to_owned());
            }
            // A failed stale-claim recovery records no failure key: the
            // unchanged source is retried next tick.
            if document.is_none() && !claim.recovering {
                let _ = sqlx::query(
                    "INSERT INTO scan_folder_files (folder_id, key, name, error)
                     VALUES ($1::uuid, $2, $3, $4) ON CONFLICT DO NOTHING",
                )
                .bind(&folder.id)
                .bind(&failed_key)
                .bind(&short)
                .bind(&message[..js::utf16_to_byte(&message, 300)])
                .execute(db)
                .await;
            }
            tracing::warn!(
                folder_id = folder.id,
                err = message,
                "scan folder: a file could not be filed"
            );
        }
    }
    Ok(error)
}

/// What one file's filing claimed so far.
#[derive(Default)]
struct Claim {
    /// The `scan_folder_files` row this content claimed.
    row: Option<String>,
    /// The document it became.
    document: Option<String>,
    /// A stale claim's recovery failed; the claim is released, not failed.
    recovering: bool,
}

struct Ctx<'a> {
    state: &'a AppState,
    db: &'a PgPool,
    folder: &'a Folder,
    principal: &'a Principal,
    max: u64,
}

/// How long a content claim may stay without its document before a later
/// sweep takes it over (a run that crashed between claim and ingestion).
const PENDING_STALE_MINUTES: i32 = 15;

/// A content key's claim: this run's to file (new, or a stale pending one
/// taken over), filed before (a document recorded), or pending elsewhere.
#[derive(Debug, PartialEq)]
enum ContentClaim {
    Mine(String),
    /// A stale pending claim: its run may have ingested the document and
    /// crashed before recording it (see [`orphan_document`]).
    TakenOver(String),
    Done,
    Pending,
}

/// Claim `key` in the folder. A row without its document is pending: only a
/// row with one counts as filed, so a crash between claim and ingestion no
/// longer reads as "filed before" and unlinks a never-ingested source.
// Deviation from Node (sweep.ts:163), which treats any existing row as filed.
async fn claim_content(
    db: &PgPool,
    folder: &str,
    key: &str,
    name: &str,
) -> Result<ContentClaim, sqlx::Error> {
    let row: Option<String> = sqlx::query_scalar(
        "INSERT INTO scan_folder_files (folder_id, key, name) VALUES ($1::uuid, $2, $3)
         ON CONFLICT DO NOTHING RETURNING id::text",
    )
    .bind(folder)
    .bind(key)
    .bind(name)
    .fetch_optional(db)
    .await?;
    if let Some(row) = row {
        return Ok(ContentClaim::Mine(row));
    }
    let stale: Option<String> = sqlx::query_scalar(
        "UPDATE scan_folder_files SET filed_at = now(), name = $3
          WHERE folder_id = $1::uuid AND key = $2 AND document_id IS NULL
            AND filed_at < now() - make_interval(mins => $4)
         RETURNING id::text",
    )
    .bind(folder)
    .bind(key)
    .bind(name)
    .bind(PENDING_STALE_MINUTES)
    .fetch_optional(db)
    .await?;
    if let Some(row) = stale {
        tracing::warn!(
            folder_id = folder,
            "scan folder: taking over a stale pending claim"
        );
        return Ok(ContentClaim::TakenOver(row));
    }
    let done: Option<bool> = sqlx::query_scalar(
        "SELECT document_id IS NOT NULL FROM scan_folder_files WHERE folder_id = $1::uuid AND key = $2",
    )
    .bind(folder)
    .bind(key)
    .fetch_optional(db)
    .await?;
    Ok(if done == Some(true) {
        ContentClaim::Done
    } else {
        ContentClaim::Pending
    })
}

/// The document a crashed run ingested for this content but never recorded
/// on its claim: same folder and size, stored bytes hashing to `key`, and no
/// claim pointing at it. Adopting it keeps a retry from filing it twice.
async fn orphan_document(
    db: &PgPool,
    folder: &str,
    key: &str,
    size: usize,
) -> Result<Option<String>, sqlx::Error> {
    let candidates: Vec<(String, String)> = sqlx::query_as(
        "SELECT d.id::text, d.storage_path FROM documents d
          WHERE d.metadata->>'source' = 'scan_folder' AND d.metadata->>'scanFolderId' = $1
            AND d.size = $2
            AND NOT EXISTS (SELECT 1 FROM scan_folder_files f WHERE f.document_id = d.id)
          ORDER BY d.created_at",
    )
    .bind(folder)
    .bind(i32::try_from(size).unwrap_or(i32::MAX))
    .fetch_all(db)
    .await?;
    for (id, path) in candidates {
        match tokio::fs::read(&path).await {
            Ok(bytes) if format!("sha256:{:x}", Sha256::digest(&bytes)) == key => {
                return Ok(Some(id));
            }
            Ok(_) => {}
            Err(err) => {
                tracing::debug!(%err, document_id = id, "scan folder: orphan candidate unreadable");
            }
        }
    }
    Ok(None)
}

/// Adopts the orphan of a taken-over claim, if there is one. Its processing
/// job is ensured before the claim records it, and only when no job for the
/// document exists yet, so a recovery repeated after any crash or error
/// queues it exactly once.
async fn adopt_orphan(
    c: &Ctx<'_>,
    row: &str,
    key: &str,
    size: usize,
) -> Result<Option<String>, sqlx::Error> {
    let Some(doc_id) = orphan_document(c.db, &c.folder.id, key, size).await? else {
        return Ok(None);
    };
    tracing::warn!(
        folder_id = c.folder.id,
        document_id = doc_id,
        "scan folder: adopting the document a crashed run ingested"
    );
    let queued = sqlx::query(
        "INSERT INTO background_jobs (kind, status, user_id, workspace_id, title, payload)
         SELECT 'document', 'queued', d.user_id::uuid, d.workspace_id, d.original_name,
                jsonb_build_object('documentId', d.id::text)
           FROM documents d
          WHERE d.id = $1::uuid AND d.status = 'queued'
            AND NOT EXISTS (SELECT 1 FROM background_jobs j
                             WHERE j.kind = 'document' AND j.payload->>'documentId' = d.id::text)",
    )
    .bind(&doc_id)
    .execute(c.db)
    .await?;
    if queued.rows_affected() > 0 {
        super::documents_worker::kick();
    }
    sqlx::query("UPDATE scan_folder_files SET document_id = $2::uuid WHERE id = $1::uuid")
        .bind(row)
        .bind(&doc_id)
        .execute(c.db)
        .await?;
    Ok(Some(doc_id))
}

/// Makes a taken-over claim stale again, so the next tick retries its
/// recovery instead of waiting [`PENDING_STALE_MINUTES`].
async fn release_claim(db: &PgPool, row: &str) {
    if let Err(err) = sqlx::query(
        "UPDATE scan_folder_files SET filed_at = now() - make_interval(mins => $2 + 1)
          WHERE id = $1::uuid AND document_id IS NULL",
    )
    .bind(row)
    .bind(PENDING_STALE_MINUTES)
    .execute(db)
    .await
    {
        tracing::warn!(%err, "scan folder: could not release a stale claim; it retries once stale");
    }
}

/// One settled file: read, claimed by its content, ingested, removed.
/// `Ok(true)`: filed now; `Ok(false)`: filed before.
async fn file_one(
    c: &Ctx<'_>,
    path: &FsPath,
    name: &str,
    claim: &mut Claim,
) -> Result<bool, String> {
    let (bytes, dev, ino) = read_regular(path, c.max)?;
    let key = format!("sha256:{:x}", Sha256::digest(&bytes));
    match claim_content(
        c.db,
        &c.folder.id,
        &key,
        &name[..js::utf16_to_byte(name, 255)],
    )
    .await
    .map_err(|e| e.to_string())?
    {
        ContentClaim::Mine(row) => claim.row = Some(row),
        ContentClaim::TakenOver(row) => match adopt_orphan(c, &row, &key, bytes.len()).await {
            Ok(Some(doc_id)) => {
                claim.row = Some(row);
                claim.document = Some(doc_id);
                remove_source(c.db, c.folder, path, dev, ino).await?;
                return Ok(true);
            }
            Ok(None) => claim.row = Some(row),
            Err(err) => {
                release_claim(c.db, &row).await;
                claim.recovering = true;
                return Err(err.to_string());
            }
        },
        ContentClaim::Done => {}
        // Another run is filing it, or crashed less than
        // `PENDING_STALE_MINUTES` ago: the source stays until it is filed.
        ContentClaim::Pending => return Ok(false),
    }
    let mut filed = false;
    if let Some(row) = &claim.row {
        let input = IngestInput {
            bytes: &bytes,
            original_name: name,
            mime_type: mime_type_of(name),
            protection_level: c.folder.default_protection_level,
            metadata: Some(json!({
                "source": "scan_folder",
                "scanFolderId": c.folder.id,
                "scanFolder": c.folder.label,
            })),
        };
        let doc = match ingest(c.state, c.principal, input).await {
            Ok(Ok(doc)) => doc,
            Ok(Err(message)) | Err(Refusal::Space(_, message)) => return Err(message),
            Err(Refusal::Fail(f)) => return Err(f.to_string()),
            Err(Refusal::Reply(_)) => return Err("Not authenticated".into()),
        };
        let doc_id = doc["id"].as_str().unwrap_or_default().to_owned();
        claim.document = Some(doc_id.clone());
        sqlx::query("UPDATE scan_folder_files SET document_id = $2::uuid WHERE id = $1::uuid")
            .bind(row)
            .bind(&doc_id)
            .execute(c.db)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(e) = doc["error"].as_str() {
            return Err(e.to_owned());
        }
        filed = true;
    }
    // Filed now or before (its document recorded).
    remove_source(c.db, c.folder, path, dev, ino).await?;
    Ok(filed)
}

/// Removes the filed source, unless its document goes with a workspace that
/// is being deleted.
async fn remove_source(
    db: &PgPool,
    folder: &Folder,
    path: &FsPath,
    dev: u64,
    ino: u64,
) -> Result<(), String> {
    let held = hold(db, folder).await?;
    remove_if_unchanged(path, dev, ino)?;
    held.commit().await.map_err(|e| e.to_string())
}

/// Removes the source if it still is the file read.
fn remove_if_unchanged(path: &FsPath, dev: u64, ino: u64) -> Result<(), String> {
    if let Ok(now) = std::fs::symlink_metadata(path)
        && now.is_file()
        && now.dev() == dev
        && now.ino() == ino
    {
        std::fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `scanDueFolders`: the cron tick's sweep over enabled folders outside
/// archived spaces, the longest unscanned first. How many files were filed.
pub(crate) async fn sweep_due(state: &AppState) -> Result<i64, Failure> {
    let folders: Vec<FolderRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {FOLDER_COLS} FROM scan_folders f
         WHERE f.enabled = true
           AND NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.id = f.workspace_id AND w.archived_at IS NOT NULL)
         ORDER BY f.last_scan_at ASC NULLS FIRST LIMIT {FOLDERS_PER_TICK}"
    )))
    .fetch_all(state.db()?)
    .await?;
    let mut filed = 0;
    for folder in folders.into_iter().map(Folder::from) {
        if let Some(r) = scan_once(state, &folder).await? {
            filed += r["filed"].as_i64().unwrap_or(0);
        }
    }
    Ok(filed)
}

/// The steps of a scan for the tests of deleting a workspace.
#[cfg(test)]
pub(crate) mod steps {
    use super::{Folder, PgPool, RUNNING, read_regular, remove_source, scan_once};

    fn running() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
        RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn begin(folder: &str) {
        running().insert(folder.to_owned());
    }

    pub(crate) fn end(folder: &str) {
        running().remove(folder);
    }

    fn folder(id: &str, path: &std::path::Path) -> Folder {
        Folder {
            id: id.to_owned(),
            user_id: String::new(),
            workspace_id: None,
            label: String::new(),
            path: path.display().to_string(),
            enabled: true,
            default_protection_level: None,
        }
    }

    /// A scan whose request goes away while it runs.
    pub(crate) async fn cancelled(state: &crate::AppState, id: &str, path: &std::path::Path) {
        let folder = folder(id, path);
        let mut scan = Box::pin(scan_once(state, &folder));
        assert!(futures_util::poll!(&mut scan).is_pending());
        assert!(running().contains(id));
        drop(scan);
        assert!(!running().contains(id));
    }

    /// As after the document of `path` is stored.
    pub(crate) async fn remove(
        db: &PgPool,
        id: &str,
        path: &std::path::Path,
    ) -> Result<(), String> {
        let folder = folder(id, path);
        let (_, dev, ino) = read_regular(path, 100)?;
        remove_source(db, &folder, path, dev, ino).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_and_mime_follow_node() {
        assert!(is_pending(".hidden"));
        assert!(is_pending("~lock.docx"));
        assert!(is_pending("a.PART"));
        assert!(is_pending("a.txt~"));
        assert!(!is_pending("a.txt"));
        assert_eq!(mime_type_of("Scan.PDF"), "application/pdf");
        assert_eq!(mime_type_of(".pdf"), "application/octet-stream");
        assert_eq!(mime_type_of("x"), "application/octet-stream");
    }

    #[test]
    fn read_regular_refuses_links_and_large_files() {
        let dir = std::env::temp_dir().join(format!("scanf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        let (bytes, _, _) = read_regular(&file, 10).unwrap();
        assert_eq!(bytes, b"hello");
        assert!(read_regular(&file, 4).unwrap_err().contains("larger"));
        let link = dir.join("l.txt");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_regular(&link, 10).is_err());
        let hard = dir.join("h.txt");
        std::fs::hard_link(&file, &hard).unwrap();
        assert!(
            read_regular(&file, 10)
                .unwrap_err()
                .contains("more than one link")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_body_matches_the_schema() {
        let b = |s: &str| {
            write_body(
                serde_json::from_str::<Value>(s)
                    .unwrap()
                    .as_object()
                    .unwrap(),
                true,
            )
        };
        assert_eq!(
            b(r#"{"path":"/x","defaultProtectionLevel":null}"#)
                .unwrap()
                .level,
            Some(None)
        );
        assert!(b(r#"{"path":""}"#).is_err());
        assert!(b(r#"{"label":"x"}"#).is_err());
        assert!(b(r#"{"path":"/x","defaultProtectionLevel":5}"#).is_err());
        assert!(b(r#"{"path":"/x","extra":1}"#).is_ok());
        assert_eq!(clip_label("  a  "), "a");
    }
}
