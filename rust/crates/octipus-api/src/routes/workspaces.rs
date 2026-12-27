//! `/api/me/workspaces` (`workspaceMeRoutes`, src/api/routes/orgs.ts) over
//! `OrgWorkspaceManager` (src/security/orgs.ts): the caller's own personal
//! workspaces.
//!
//! Node keeps a map of workspace rows in process memory
//! (src/security/workspace-fs.ts `workspaceRows`), but its workspace
//! resolver re-reads and re-notes the row on every request that acts in a
//! workspace (`findOwnedById` / `findOwnedBySlug` / `ensureDefaultWorkspace`),
//! so a row created, moved or deleted here is seen by Node's next request in
//! it. A user without a default workspace never reaches these handlers: the
//! pipeline hands that request to Node, which creates the default.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use octipus_models::js;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};

use crate::AppState;
use crate::companion_dispatch::LEFTOVER;
use crate::pipeline::{Failure, Native, Principal, Reply};

/// One `workspaces` row as Drizzle returns it (schema field order,
/// timestamps as `Date.toISOString`), for the row aliased `w`.
const ROW_JSON: &str = r#"json_build_object(
    'id', w.id, 'userId', w.user_id, 'kind', w.kind, 'createdBy', w.created_by,
    'archivedAt', to_char(w.archived_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'agentEditMode', w.agent_edit_mode, 'agentFunding', w.agent_funding,
    'sponsorUserId', w.sponsor_user_id, 'sponsorModels', w.sponsor_models,
    'slug', w.slug, 'name', w.name, 'isDefault', w.is_default, 'filesDir', w.files_dir,
    'metadata', w.metadata,
    'createdAt', to_char(w.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(w.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// The `transfer: 'move'` tables of `WORKSPACE_TABLES`
/// (src/db/workspace-tables.ts), their owner column and its SQL type (some
/// older tables keep the user id as `text`), in that order. `vault` is
/// re-encrypted for the recipient instead of a plain update.
const MOVE_TABLES: [(&str, &str, &str); 25] = [
    ("agent_events", "user_id", "text"),
    ("agents", "user_id", "text"),
    ("background_jobs", "user_id", "uuid"),
    ("cases", "user_id", "uuid"),
    ("contacts", "user_id", "uuid"),
    ("documents", "user_id", "text"),
    ("embeddings", "user_id", "uuid"),
    ("hooks", "user_id", "uuid"),
    ("index_backlog", "owner_user_id", "uuid"),
    ("knowledge_links", "user_id", "uuid"),
    ("mail_accounts", "user_id", "uuid"),
    ("mail_messages", "user_id", "uuid"),
    ("memories", "user_id", "uuid"),
    ("notes", "user_id", "uuid"),
    ("pipelines", "user_id", "uuid"),
    ("records", "user_id", "uuid"),
    ("record_types", "user_id", "uuid"),
    ("sessions", "user_id", "uuid"),
    ("swarm_nodes", "user_id", "text"),
    ("task_state", "user_id", "uuid"),
    ("tasks", "user_id", "uuid"),
    ("task_lists", "user_id", "uuid"),
    ("trajectory_runs", "user_id", "uuid"),
    ("vault", "user_id", "text"),
    ("workspace_repos", "user_id", "uuid"),
];

const NOT_FOUND: &str = "Workspace not found";

// ── body ────────────────────────────────────────────────────────────

/// Whether the front buffers the body of this request (`rest` follows
/// `/api/me/workspaces`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    match *method {
        Method::POST => rest.is_empty() || rest == "/" || rest.ends_with("/transfer"),
        Method::PATCH => true,
        Method::PUT => rest.ends_with("/project"),
        _ => false,
    }
}

// ── helpers ──────────────────────────────────────────────────────────────

fn status(code: StatusCode, body: Value) -> Reply {
    Reply::status(code, body)
}

pub(crate) fn coded(code: StatusCode, error: &str, slug: &str) -> Reply {
    status(code, json!({ "error": error, "code": slug }))
}

fn not_found() -> Reply {
    status(StatusCode::NOT_FOUND, json!({ "error": NOT_FOUND }))
}

/// `requireAuth`: 401 `Authentication required`.
fn user_id(p: &Principal) -> Result<&str, Reply> {
    p.user.as_ref().map(|u| u.id.as_str()).ok_or_else(|| {
        status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        )
    })
}

macro_rules! user_or_reply {
    ($p:expr) => {
        match user_id(&$p) {
            Ok(u) => u,
            Err(reply) => return Ok(reply),
        }
    };
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

pub(crate) fn body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(invalid()),
    }
}

/// A `t.String({ minLength, maxLength })` member (UTF-16 lengths); `None`
/// when absent and optional.
pub(crate) fn string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
    required: bool,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None if !required => Ok(None),
        Some(Value::String(s)) if (min..=max).contains(&s.encode_utf16().count()) => Ok(Some(s)),
        _ => Err(invalid()),
    }
}

/// `String.prototype.trim` (JS whitespace: no U+0085, plus U+FEFF).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}'))
}

/// `SLUG_PATTERN`: `^[a-z0-9](?:[a-z0-9-]{0,30}[a-z0-9])?$`.
pub(crate) fn slug_ok(slug: &str) -> bool {
    let b = slug.as_bytes();
    let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    !b.is_empty()
        && b.len() <= 32
        && edge(b[0])
        && edge(b[b.len() - 1])
        && b.iter().all(|&c| edge(c) || c == b'-')
}

/// `assertName`: the trimmed name, or the 400 `invalid_name` reply.
pub(crate) fn checked_name(name: &str) -> Result<&str, Reply> {
    let trimmed = js_trim(name);
    let len = trimmed.encode_utf16().count();
    if len == 0 || len > 120 {
        return Err(coded(
            StatusCode::BAD_REQUEST,
            "name must be 1–120 characters",
            "invalid_name",
        ));
    }
    Ok(trimmed)
}

fn parse(row: &str) -> Result<Value, Failure> {
    serde_json::from_str(row).map_err(|e| Failure::internal(e.to_string()))
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

/// `findOwnedById` as JSON text with its kind, default flag and files dir.
struct Owned {
    json: String,
    kind: String,
    is_default: bool,
    files_dir: String,
    slug: String,
}

async fn find_owned(db: &PgPool, user: &str, id: &str) -> Result<Option<Owned>, Failure> {
    let row: Option<(String, String, bool, String, String)> =
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {ROW_JSON}, w.kind, w.is_default, w.files_dir, w.slug FROM workspaces w
             WHERE w.id = $1::uuid AND w.user_id = $2::uuid LIMIT 1"
        )))
        .bind(id)
        .bind(user)
        .fetch_optional(db)
        .await?;
    Ok(row.map(|(json, kind, is_default, files_dir, slug)| Owned {
        json,
        kind,
        is_default,
        files_dir,
        slug,
    }))
}

/// `configuredDataRoot`: `path.resolve(workspace.rootPath || './workspace')`.
async fn data_root(native: &Native) -> Result<PathBuf, Failure> {
    let snap = native
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    let configured = snap
        .service
        .get("workspace.rootPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("./workspace")
        .to_owned();
    let path = PathBuf::from(configured);
    if path.is_absolute() {
        return Ok(path);
    }
    // ponytail: `path.resolve` also folds `..`; Node and the front share a
    // working directory, so the joined path names the same directory.
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .map_err(|e| Failure::internal(e.to_string()))
}

/// `workspaceDir`: `<root>/users/<user>/workspaces/<filesDir>`.
fn workspace_dir(root: &FsPath, user: &str, files_dir: &str) -> Result<PathBuf, Failure> {
    let real_user = crate::pipeline::workspace::is_uuid(user);
    let dir_ok = !files_dir.is_empty()
        && files_dir
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-');
    if !real_user || !dir_ok {
        return Err(Failure::internal(format!(
            "not a workspace directory: {user}/{files_dir}"
        )));
    }
    Ok(root
        .join("users")
        .join(user)
        .join("workspaces")
        .join(files_dir))
}

// ── routes ───────────────────────────────────────────────────────────────

/// `GET /api/me/workspaces`: `{ workspaces }` (`listOwn`).
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = user_or_reply!(p);
    // ponytail: `listOwn` has no ORDER BY either; both sides return heap order.
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM workspaces w WHERE w.user_id = $1::uuid"
    )))
    .bind(user)
    .fetch_all(state.db()?)
    .await?;
    let workspaces = rows
        .iter()
        .map(|r| parse(r))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Reply::ok(json!({ "workspaces": workspaces })))
}

/// `POST /api/me/workspaces`: 201 with the new row (`createWorkspace`).
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let slug = string(&b, "slug", 1, 32, true)?.unwrap_or_default();
    let name = string(&b, "name", 1, 120, true)?.unwrap_or_default();
    let is_default = match b.get("isDefault") {
        None => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => return Err(invalid()),
    };
    let user = user_or_reply!(p);
    if !slug_ok(slug) {
        return Ok(coded(
            StatusCode::BAD_REQUEST,
            "slug must be lowercase alphanumerics + hyphens (max 32 chars)",
            "invalid_slug",
        ));
    }
    let name = match checked_name(name) {
        Ok(n) => n,
        Err(reply) => return Ok(reply),
    };
    let db = state.db()?;
    let taken: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM workspaces WHERE user_id = $1::uuid AND slug = $2 LIMIT 1",
    )
    .bind(user)
    .bind(slug)
    .fetch_optional(db)
    .await?;
    if taken.is_some() {
        return Ok(coded(
            StatusCode::CONFLICT,
            &format!("workspace slug \"{slug}\" already exists for this user"),
            "slug_conflict",
        ));
    }
    if is_default {
        sqlx::query(
            "UPDATE workspaces SET is_default = false, updated_at = now()
             WHERE user_id = $1::uuid AND is_default = true",
        )
        .bind(user)
        .execute(db)
        .await?;
    }
    // `newWorkspaceRow`: the files live under the row's own id.
    let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH n AS (SELECT gen_random_uuid() AS id),
         w AS (
           INSERT INTO workspaces (id, user_id, slug, name, is_default, files_dir)
           SELECT n.id, $1::uuid, $2, $3, $4, n.id::text FROM n RETURNING *)
         SELECT {ROW_JSON} FROM w"
    )))
    .bind(user)
    .bind(slug)
    .bind(name)
    .bind(is_default)
    .fetch_one(db)
    .await?;
    Ok(Reply::status(StatusCode::CREATED, parse(&row)?))
}

/// `PATCH /api/me/workspaces/{id}`: the changed row (`rename`). `fullTrace`
/// opts the caller's own personal workspace in to full traces
/// ([`crate::trace_store`]) or out again; setting it also resumes tracing
/// paused at the space cap. An admin acting as the user cannot consent for
/// them, only withdraw the consent.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let full_trace = match b.get("fullTrace") {
        None => None,
        Some(Value::Bool(v)) => Some(*v),
        Some(_) => return Err(invalid()),
    };
    let name = string(&b, "name", 1, 120, full_trace.is_none())?;
    let user = user_or_reply!(p);
    let name = match name.map(checked_name).transpose() {
        Ok(n) => n,
        Err(reply) => return Ok(reply),
    };
    let impersonated = p.user.as_ref().is_some_and(|u| u.actor_user_id.is_some());
    if full_trace == Some(true) && impersonated {
        return Ok(coded(
            StatusCode::FORBIDDEN,
            "only the workspace owner can turn on full traces, not an admin acting as them",
            "impersonating",
        ));
    }
    // A shared workspace has no owning user, so it is not found here.
    let db = state.db()?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH w AS (
           UPDATE workspaces SET name = coalesce($3, name), updated_at = now(),
             metadata = CASE WHEN $4::boolean IS NULL THEN metadata
               ELSE (metadata - 'traceFull') || jsonb_build_object('fullTrace', $4::boolean) END
           WHERE id = $1::uuid AND user_id = $2::uuid RETURNING *)
         SELECT {ROW_JSON} FROM w"
    )))
    .bind(&id)
    .bind(user)
    .bind(name)
    .bind(full_trace)
    .fetch_optional(db)
    .await?;
    match row {
        Some(r) => Ok(Reply::ok(parse(&r)?)),
        None => Ok(not_found()),
    }
}

/// `POST /api/me/workspaces/{id}/default` (`setDefault`).
pub(crate) async fn set_default(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let user = user_or_reply!(p);
    let db = state.db()?;
    let Some(target) = find_owned(db, user, &id).await? else {
        return Ok(not_found());
    };
    if target.is_default {
        return Ok(Reply::ok(parse(&target.json)?));
    }
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE workspaces SET is_default = false, updated_at = now()
         WHERE user_id = $1::uuid AND is_default = true",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH w AS (
           UPDATE workspaces SET is_default = true, updated_at = now()
           WHERE id = $1::uuid AND user_id = $2::uuid RETURNING *)
         SELECT {ROW_JSON} FROM w"
    )))
    .bind(&id)
    .bind(user)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    match row {
        Some(r) => Ok(Reply::ok(parse(&r)?)),
        None => Ok(not_found()),
    }
}

/// `DELETE /api/me/workspaces/{id}`: `{ deleted: true }` (`delete`). Its
/// rows become user-level (`ON DELETE SET NULL`); a note whose slug the user
/// already has at user level gets the `-<id prefix>` suffix first. The
/// files go once the row is gone.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let user = user_or_reply!(p);
    let native = native(&state)?;
    let db = &native.db;
    let Some(existing) = find_owned(db, user, &id).await? else {
        return Ok(not_found());
    };
    if existing.kind != "personal" {
        return Ok(coded(
            StatusCode::NOT_FOUND,
            "workspace not found or not owned by caller",
            "workspace_not_found",
        ));
    }
    if existing.is_default {
        return Ok(coded(
            StatusCode::BAD_REQUEST,
            "cannot delete the default workspace; promote another one first",
            "cannot_delete_default",
        ));
    }
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE notes SET slug = notes.slug || '-' || left(notes.id::text, 8)
         WHERE notes.workspace_id = $1::uuid
           AND EXISTS (SELECT 1 FROM notes u WHERE u.user_id = notes.user_id AND u.workspace_id IS NULL AND u.slug = notes.slug)",
    )
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    // The links it leaves behind apply to everything: one that is there already stays.
    sqlx::query(
        "DELETE FROM knowledge_links k USING knowledge_links u
         WHERE k.workspace_id = $1::uuid AND u.workspace_id IS NULL AND u.user_id = k.user_id
           AND u.from_type = k.from_type AND u.from_id = k.from_id AND u.to_ref = k.to_ref AND u.link_type = k.link_type",
    )
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    let deleted = sqlx::query(
        "DELETE FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid AND kind = 'personal'",
    )
    .bind(&id)
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    tx.commit().await?;
    if !deleted {
        return Ok(not_found());
    }
    crate::trace_store::workspace_deleted(&state, &id).await;
    // `removeWorkspaceFiles`: `rm -rf`, a missing directory is fine.
    let dir = workspace_dir(&data_root(native).await?, user, &existing.files_dir)?;
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Failure::internal(e.to_string())),
    }
    Ok(Reply::ok(json!({ "deleted": true })))
}

/// `POST /api/me/workspaces/{id}/transfer` (`transfer`): the moved row.
// The steps of Node's single transaction, in its order.
#[allow(clippy::too_many_lines)]
pub(crate) async fn transfer(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let by_id = string(&b, "recipientUserId", 0, usize::MAX, false)?;
    let by_name = string(&b, "recipientUsername", 0, usize::MAX, false)?;
    let actor = user_or_reply!(p);
    let native = native(&state)?;
    let db = &native.db;
    let mut recipient = by_id.filter(|s| !s.is_empty()).map(str::to_owned);
    if recipient.is_none()
        && let Some(name) = by_name.filter(|s| !s.is_empty())
    {
        let found: Option<String> =
            sqlx::query_scalar("SELECT id::text FROM users WHERE username = $1 LIMIT 1")
                .bind(name)
                .fetch_optional(db)
                .await?;
        let Some(found) = found else {
            return Ok(coded(
                StatusCode::NOT_FOUND,
                "recipient user not found",
                "recipient_not_found",
            ));
        };
        recipient = Some(found);
    }
    let Some(recipient) = recipient else {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "recipientUserId or recipientUsername required" }),
        ));
    };
    if actor == recipient {
        return Ok(coded(
            StatusCode::BAD_REQUEST,
            "cannot transfer a workspace to yourself",
            "cannot_transfer_to_self",
        ));
    }
    let Some(owned) = find_owned(db, actor, &id).await? else {
        return Ok(coded(
            StatusCode::NOT_FOUND,
            "workspace not found or not owned by caller",
            "workspace_not_found",
        ));
    };
    let live: Option<(bool, String)> =
        sqlx::query_as("SELECT is_active, kind FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(&recipient)
            .fetch_optional(db)
            .await?;
    // A remote member's row (S7) owns nothing here.
    if !live.is_some_and(|(active, kind)| active && kind == "local") {
        return Ok(coded(
            StatusCode::NOT_FOUND,
            "recipient user not found or inactive",
            "recipient_not_found",
        ));
    }
    let actor_name: Option<String> =
        sqlx::query_scalar("SELECT username FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(actor)
            .fetch_optional(db)
            .await?;
    let tag: String = actor_name
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| actor.to_owned())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .map(|c| c.to_ascii_lowercase())
        .take(16)
        .collect();
    let tag = if tag.is_empty() {
        "prev".to_owned()
    } else {
        tag
    };
    let collides: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM workspaces WHERE user_id = $1::uuid AND slug = $2 LIMIT 1",
    )
    .bind(&recipient)
    .bind(&owned.slug)
    .fetch_optional(db)
    .await?;
    let final_slug = if collides.is_some() {
        // ASCII only: the slug pattern and the tag filter guarantee it.
        let candidate: String = format!("{}-from-{tag}", owned.slug)
            .chars()
            .take(32)
            .collect();
        candidate
    } else {
        owned.slug.clone()
    };

    let root = data_root(native).await?;
    let from = workspace_dir(&root, actor, &owned.files_dir)?;
    let to = workspace_dir(&root, &recipient, &id)?;
    let keys = native.vault_keys().await?;

    let mut tx = db.begin().await?;
    let updated: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH w AS (
           UPDATE workspaces SET user_id = $3::uuid, slug = $4, is_default = false, files_dir = $1, updated_at = now(),
             metadata = metadata - ARRAY['fullTrace', 'traceFull']
           WHERE id = $1::uuid AND user_id = $2::uuid RETURNING *)
         SELECT {ROW_JSON} FROM w"
    )))
    .bind(&id)
    .bind(actor)
    .bind(&recipient)
    .bind(&final_slug)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(updated) = updated else {
        return Ok(coded(
            StatusCode::NOT_FOUND,
            "workspace disappeared mid-transfer",
            "workspace_not_found",
        ));
    };
    if busy(&mut tx, &id, actor).await? {
        return Ok(coded(
            StatusCode::CONFLICT,
            "Finish or reconcile running work before transferring this workspace",
            "workspace_busy",
        ));
    }
    for (table, owner, ty) in MOVE_TABLES {
        if table == "vault" {
            reencrypt_vault(&mut tx, &keys, &id, actor, &recipient).await?;
            continue;
        }
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE \"{table}\" SET \"{owner}\" = $2::{ty} WHERE workspace_id = $1::uuid AND \"{owner}\" = $3::{ty}"
        )))
        .bind(&id)
        .bind(&recipient)
        .bind(actor)
        .execute(&mut *tx)
        .await?;
    }
    retire_companion(&mut tx, &id, actor).await?;
    crate::workspace_project::forget(&mut tx, &id).await?;

    // `moveWorkspaceFiles`: the rename is the last step inside the
    // transaction; a failed commit renames the directory back.
    let moved = match move_files(&from, &to).await {
        Ok(moved) => moved,
        Err(message) => {
            return Ok(coded(
                StatusCode::CONFLICT,
                &format!("workspace files could not be moved: {message}"),
                "files_conflict",
            ));
        }
    };
    if let Err(err) = tx.commit().await {
        if moved {
            let _ = tokio::fs::rename(&to, &from).await;
        }
        return Err(err.into());
    }
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1::uuid, 'settings_changed', 'workspace', $2, $3::jsonb)",
    )
    .bind(actor)
    .bind(&id)
    .bind(
        json!({
            "event": "workspace_transferred",
            "from": actor,
            "to": recipient,
            "originalSlug": owned.slug,
            "finalSlug": final_slug,
        })
        .to_string(),
    )
    .execute(db)
    .await?;
    tracing::info!(
        workspace_id = id,
        from = actor,
        to = recipient,
        slug = final_slug,
        "Workspace ownership transferred"
    );
    Ok(Reply::ok(parse(&updated)?))
}

/// Running or unresolved work the transfer must not take over: Companion
/// journals (locked first, as Node does), running agents and pipelines.
async fn busy(tx: &mut Transaction<'_, Postgres>, ws: &str, actor: &str) -> Result<bool, Failure> {
    for lock in [
        "SELECT a.id FROM companion_actions a JOIN companion_goals g ON g.id = a.goal_id
         WHERE g.workspace_id = $1::uuid AND g.user_id = $2::uuid FOR UPDATE OF a",
        "SELECT id FROM companion_settings WHERE workspace_id = $1::uuid AND user_id = $2::uuid FOR UPDATE",
        "SELECT a.id FROM companion_activations a JOIN companion_goals g ON g.id = a.goal_id
         WHERE g.workspace_id = $1::uuid AND g.user_id = $2::uuid FOR UPDATE OF a",
    ] {
        sqlx::query(lock)
            .bind(ws)
            .bind(actor)
            .execute(&mut **tx)
            .await?;
    }
    let busy: bool = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM companion_actions a JOIN companion_goals g ON g.id = a.goal_id
            WHERE g.workspace_id = $1::uuid AND g.user_id = $2::uuid AND a.status IN ('running','unknown') AND ({LEFTOVER}) IS NOT TRUE)
         OR EXISTS (SELECT 1 FROM companion_activations a JOIN companion_goals g ON g.id = a.goal_id
            WHERE g.workspace_id = $1::uuid AND g.user_id = $2::uuid AND a.status IN ('queued','launched','restarted','unknown'))
         OR EXISTS (SELECT 1 FROM companion_wakes w JOIN companion_settings c ON c.id = w.settings_id
            WHERE c.workspace_id = $1::uuid AND c.user_id = $2::uuid AND w.status IN ('running','unknown'))
         OR EXISTS (SELECT 1 FROM agents WHERE workspace_id = $1::uuid AND user_id = $2 AND status = 'running')
         OR EXISTS (SELECT 1 FROM pipelines WHERE workspace_id = $1::uuid AND user_id = $2::uuid
            AND status IN ('running','awaiting_approval'))"
    )))
    .bind(ws)
    .bind(actor)
    .fetch_one(&mut **tx)
    .await?;
    Ok(busy)
}

/// `reencryptVaultRowForOwner` for every workspace-scoped secret of the
/// previous owner in this workspace: decrypted under the old owner's key,
/// sealed under the recipient's (no trim), owner rewritten.
async fn reencrypt_vault(
    tx: &mut Transaction<'_, Postgres>,
    keys: &octipus_security::vault::VaultKeys,
    ws: &str,
    actor: &str,
    recipient: &str,
) -> Result<(), Failure> {
    let rows: Vec<(String, String, String, String, Option<i32>)> = sqlx::query_as(
        "SELECT id::text, encrypted_value, encryption_iv, encryption_auth_tag, key_version FROM vault
         WHERE workspace_id = $1::uuid AND scope = 'workspace' AND user_id = $2",
    )
    .bind(ws)
    .bind(actor)
    .fetch_all(&mut **tx)
    .await?;
    let crypto = |e: octipus_security::SecurityError| Failure::internal(e.to_string());
    for (row_id, value, iv, tag, version) in rows {
        let ct = VaultCiphertext {
            encrypted_value: value,
            encryption_iv: iv,
            encryption_auth_tag: tag,
            key_version: version.unwrap_or(0),
        };
        let old = VaultKeyRow {
            scope: "workspace",
            user_id: actor,
            workspace_id: Some(ws),
        };
        let new = VaultKeyRow {
            scope: "workspace",
            user_id: recipient,
            workspace_id: Some(ws),
        };
        let plain = keys.decrypt_row(old, &ct).map_err(crypto)?;
        let sealed = keys.seal_for_row(new, &plain.plaintext).map_err(crypto)?;
        sqlx::query(
            "UPDATE vault SET encrypted_value = $2, encryption_iv = $3, encryption_auth_tag = $4,
               key_version = $5, user_id = $6, updated_at = now() WHERE id = $1::uuid",
        )
        .bind(&row_id)
        .bind(&sealed.encrypted_value)
        .bind(&sealed.encryption_iv)
        .bind(&sealed.encryption_auth_tag)
        .bind(sealed.key_version)
        .bind(recipient)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Personal automation consent does not move with the content: queued
/// Companion actions are cancelled, session links released, goals paused and
/// unauthorised, the workspace's Companion switched off.
async fn retire_companion(
    tx: &mut Transaction<'_, Postgres>,
    ws: &str,
    actor: &str,
) -> Result<(), Failure> {
    for sql in [
        "UPDATE companion_actions SET status = 'cancelled', updated_at = now()
         WHERE status = 'queued' AND goal_id IN (SELECT id FROM companion_goals WHERE workspace_id = $1::uuid AND user_id = $2::uuid)",
        "UPDATE companion_session_links SET active = false, released_at = now()
         WHERE active AND goal_id IN (SELECT id FROM companion_goals WHERE workspace_id = $1::uuid AND user_id = $2::uuid)",
        "UPDATE companion_goals SET execution_policy = NULL, revision = revision + 1, updated_at = now(),
           state = CASE WHEN state IN ('completed','cancelled') THEN state ELSE 'paused' END
         WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
        "UPDATE companion_settings SET enabled = false, approved_at = NULL, revision = revision + 1, updated_at = now()
         WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
    ] {
        sqlx::query(sql).bind(ws).bind(actor).execute(&mut **tx).await?;
    }
    Ok(())
}

/// One rename; a missing source has nothing to move (`Ok(false)`), an
/// existing target is refused rather than merged.
async fn move_files(from: &FsPath, to: &FsPath) -> Result<bool, String> {
    if !tokio::fs::try_exists(from).await.unwrap_or(false) {
        return Ok(false);
    }
    if tokio::fs::try_exists(to).await.unwrap_or(false) {
        return Err(format!(
            "cannot move workspace files: {} already exists",
            to.display()
        ));
    }
    if let Some(parent) = to.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    tokio::fs::rename(from, to)
        .await
        .map(|()| true)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{js_trim, slug_ok};

    #[test]
    fn slug_pattern_matches_node() {
        for ok in ["a", "conf-ws", "a1", "0-9", &"a".repeat(32)] {
            assert!(slug_ok(ok), "{ok}");
        }
        for bad in ["", "-a", "a-", "Not A Slug!", "ä", &"a".repeat(33), "a_b"] {
            assert!(!slug_ok(bad), "{bad}");
        }
    }

    #[test]
    fn trim_is_js_trim() {
        assert_eq!(js_trim("\u{FEFF} x \t"), "x");
        assert_eq!(js_trim("\u{0085}x"), "\u{0085}x");
    }
}
