//! `/api/notes` in a space, over this front's live document hub:
//! revisions (list, one, restore), the editor's merge, edit proposals (list,
//! accept, reject) and archive/delete here; the other routes read the
//! space's notes through [`Space::rule`] and write a note's text through
//! [`write_text`] ([`super::notes_write`]). src/api/routes/notes.ts over
//! `NoteService.writeSpaceBody` / `archive` / `remove`
//! (src/core/knowledge/notes.ts), `edit-proposals.ts` and
//! `live-documents.ts`.
//!
//! A write normalizes its to-do markers and reconciles the to-dos whose
//! lines it ticked ([`note_lines::reconcile`]), as `writeSpaceBody`.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use octipus_collab::hub::{self, Origin, RevisionKind};
use octipus_collab::text_merge::merge3;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::{ROW_JSON, rows};
use super::notes_write::{MARKER, carries_template, text};
use super::spaces::{self, Membership, Out, Refusal, Sp, done, iso, refuse};
use super::tasks::note_lines;
use crate::AppState;
use crate::collab_host::Docs;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

/// The request's space note scope (`noteRepos(principal).noteScope`).
#[derive(Clone)]
pub(crate) struct Space {
    pub(crate) ws: String,
    pub(crate) user: String,
    pub(crate) role: String,
    pub(crate) archived: bool,
    /// A guest's folders (slug form); None for a member.
    pub(crate) folders: Option<Vec<String>>,
}

/// A SQL string literal (standard conforming strings).
fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl Space {
    /// `owner(scope)` over `n` with `$2` the space: its notes, a guest's
    /// folders only (spelled in as literals, slug form).
    pub(crate) fn rule(&self) -> String {
        let base = "n.workspace_id = $2::uuid";
        match &self.folders {
            None => base.to_owned(),
            Some(f) if f.is_empty() => format!("{base} AND FALSE"),
            Some(f) => {
                let any: Vec<String> = f
                    .iter()
                    .map(|f| {
                        let l = literal(f);
                        format!("(n.slug = {l} OR starts_with(n.slug, {l} || '/'))")
                    })
                    .collect();
                format!("{base} AND ({})", any.join(" OR "))
            }
        }
    }

    /// `linkScope` over `k` with `$2` the space: its edges; a guest's only
    /// between notes of their folders, and their notes' unresolved links.
    pub(crate) fn link_rule(&self) -> String {
        let base = "k.workspace_id = $2::uuid";
        if self.folders.is_none() {
            return base.to_owned();
        }
        let mine = format!("(SELECT n.id FROM notes n WHERE {})", self.rule());
        format!(
            "{base} AND k.from_type = 'note' AND k.from_id IN {mine}
             AND (k.to_id IS NULL OR (k.to_type = 'note' AND k.to_id IN {mine}))"
        )
    }

    /// `assertNoteAccess(scope, action)` as its `SpaceError` reply.
    pub(crate) fn refused(&self, action: &str) -> Option<Reply> {
        match access(self, action) {
            Ok(()) => None,
            Err(r) => Some(done(Err(r)).unwrap_or_else(|f| {
                tracing::error!(?f, "space note access check failed");
                Reply::status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "Internal server error" }),
                )
            })),
        }
    }

    /// `can(role, 'write') && !archived`: a reader who may write.
    pub(crate) fn may_write(&self) -> bool {
        access(self, "write").is_ok()
    }

    /// `memberPrincipal(user, ws)`: the member acting in the space.
    pub(crate) fn principal(&self) -> Principal {
        Principal {
            user: Some(crate::pipeline::User {
                id: self.user.clone(),
                username: String::new(),
                is_admin: false,
                scopes: Vec::new(),
                credential: crate::pipeline::Credential::ApiToken,
                actor_user_id: None,
            }),
            workspace: Some(Workspace::Shared {
                id: self.ws.clone(),
                role: self.role.clone(),
                archived: self.archived,
            }),
        }
    }
}

/// `n.slug` in the scope's folders, `$2` the folder list (null: everyone's).
const IN_FOLDERS: &str = "($2::text[] IS NULL OR EXISTS (SELECT 1 FROM unnest($2::text[]) f
     WHERE n.slug = f OR starts_with(n.slug, f || '/')))";

fn not_authenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

fn status(code: StatusCode, error: &str) -> Reply {
    Reply::status(code, json!({ "error": error }))
}

/// The request's space scope: None for a personal request (the route's
/// own space-only answer).
async fn scope(sp: &Sp<'_>, p: &Principal) -> Out<Option<Space>> {
    let (Some(user), Some(Workspace::Shared { id, role, archived })) = (&p.user, &p.workspace)
    else {
        return Ok(None);
    };
    let folders = if role == "guest" {
        let m = spaces::membership_of(sp, &user.id, id).await?;
        let mut folders: Vec<String> = vec![];
        for f in m
            .and_then(|m| m.scope)
            .map(|s| s.folders)
            .unwrap_or_default()
        {
            let f = octipus_rag::slugify(&f);
            if !f.is_empty() && !folders.contains(&f) {
                folders.push(f);
            }
        }
        Some(folders)
    } else {
        None
    };
    Ok(Some(Space {
        ws: id.clone(),
        user: user.id.clone(),
        role: role.clone(),
        archived: *archived,
        folders,
    }))
}

/// `assertNoteAccess`.
fn access(s: &Space, action: &str) -> Out<()> {
    if s.archived && action != "read" {
        return refuse("archived", "This space is archived");
    }
    spaces::require_can(
        Some(Membership {
            role: s.role.clone(),
            scope: None,
            remote: None,
        }),
        action,
    )
    .map(|_| ())
}

/// `store(scope).getById`: the scope's note, archived ones included.
async fn note(db: &PgPool, s: &Space, id: &str) -> Result<Option<Value>, Failure> {
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n WHERE n.id = $3::uuid AND n.workspace_id = $1::uuid
           AND {IN_FOLDERS} LIMIT 1"
    )))
    .bind(&s.ws)
    .bind(&s.folders)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&row.into_iter().collect::<Vec<_>>())?.pop())
}

/// `NoteService.getById` in a space: an open note reads as its live text.
async fn live_note(
    db: &PgPool,
    docs: &Docs,
    s: &Space,
    id: &str,
) -> Result<Option<Value>, Failure> {
    let Some(mut n) = note(db, s, id).await? else {
        return Ok(None);
    };
    if let Some(live) = docs.read_live(id).await {
        n["body"] = json!(live.text);
        n["bodySha256"] = json!(live.sha256);
    }
    Ok(Some(n))
}

/// List just the note metadata visible to a federated visitor.
pub(crate) async fn federation_list(sp: &Sp<'_>, p: &Principal) -> Out<Value> {
    let Some(s) = scope(sp, p).await? else {
        return refuse("not_found", "Space not found");
    };
    access(&s, "read")?;
    let result: Vec<spaces::Jsonb> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', n.id, 'title', n.title, 'slug', n.slug, 'updatedAt', {})::text
         FROM notes n WHERE n.workspace_id = $1::uuid AND n.archived_at IS NULL AND {IN_FOLDERS}
         ORDER BY n.pinned DESC, (n.note_kind = 'lesson' OR 'session-learning' = ANY(n.tags)),
                  n.updated_at DESC, n.id DESC LIMIT 500",
        iso("n.updated_at")
    )))
    .bind(s.ws)
    .bind(s.folders)
    .fetch_all(sp.db)
    .await?;
    Ok(json!({"notes": result.into_iter().map(|note| note.0).collect::<Vec<_>>()}))
}

/// Read the visitor's scoped note, with live text from the native document hub.
pub(crate) async fn federation_read(
    state: &AppState,
    sp: &Sp<'_>,
    p: &Principal,
    id: &str,
) -> Out<Value> {
    let Some(s) = scope(sp, p).await? else {
        return refuse("not_found", "Space not found");
    };
    access(&s, "read")?;
    let value = match crate::collab_host::docs(state).await {
        Some(docs) => live_note(sp.db, &docs, &s, id).await?,
        None => note(sp.db, &s, id).await?,
    };
    let Some(n) = value else {
        return refuse("not_found", "Note not found");
    };
    Ok(
        json!({"id":n["id"],"title":n["title"],"slug":n["slug"],"body":n["body"],
        "bodySha256":n["bodySha256"],"updatedAt":n["updatedAt"]}),
    )
}

/// Keep one pending proposal for a note and its remote proposer.
pub(crate) async fn federation_propose(
    state: &AppState,
    sp: &Sp<'_>,
    p: &Principal,
    (id, sha, body, title): (&str, &str, &str, Option<&str>),
) -> Out<Value> {
    let Some(s) = scope(sp, p).await? else {
        return refuse("not_found", "Space not found");
    };
    access(&s, "run_agent_write")?;
    if body.len() > max_bytes(sp) {
        return refuse("too_large", "Note body exceeds the space note size limit");
    }
    let docs = crate::collab_host::docs(state).await;
    let current = match &docs {
        Some(docs) => live_note(sp.db, docs, &s, id).await?,
        None => note(sp.db, &s, id).await?,
    };
    let Some(current) = current else {
        return refuse("not_found", "Note not found");
    };
    let base = if current["bodySha256"] == sha {
        current["body"].as_str().map(str::to_owned)
    } else if let Some(docs) = &docs {
        docs.base_text(id, sha).await
    } else {
        None
    };
    let Some(base) = base.filter(|base| octipus_rag::sha256_hex(base) == sha) else {
        return refuse("stale", "The note changed since it was read: read it again");
    };
    let row: spaces::Jsonb = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO note_edit_proposals (note_id, workspace_id, user_id, proposer_key, title, base_body, base_sha256, body)
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8)
         ON CONFLICT (note_id, (coalesce(session_id::text, proposer_key))) WHERE status = 'pending'
         DO UPDATE SET title = EXCLUDED.title, base_body = EXCLUDED.base_body,
           base_sha256 = EXCLUDED.base_sha256, body = EXCLUDED.body, updated_at = clock_timestamp()
         RETURNING json_build_object('id', id, 'noteId', note_id, 'status', status, 'updatedAt', {})::text",
        iso("updated_at")
    )))
    .bind(id)
    .bind(&s.ws)
    .bind(&s.user)
    .bind(format!("remote:{}", s.user))
    .bind(title)
    .bind(base)
    .bind(sha)
    .bind(body)
    .fetch_one(sp.db)
    .await?;
    proposals_changed(sp, &s.ws, id).await;
    Ok(json!({"proposal":row.0}))
}

/// What a space body write did (`SpaceBodyWriteResult`).
pub(crate) struct Written {
    pub(crate) changed: bool,
    pub(crate) merged: bool,
    pub(crate) sha256: String,
    pub(crate) revision_id: Option<String>,
}

/// A write refused by the hub, or a space refusal / failure.
enum WriteError {
    Hub(hub::Error),
    Out(Refusal),
}

impl From<hub::Error> for WriteError {
    fn from(e: hub::Error) -> Self {
        Self::Hub(e)
    }
}

impl From<Refusal> for WriteError {
    fn from(e: Refusal) -> Self {
        Self::Out(e)
    }
}

impl From<Failure> for WriteError {
    fn from(e: Failure) -> Self {
        Self::Out(Refusal::Fail(e))
    }
}

/// `liveWriteError`: the hub's refusals as replies; anything else fails.
fn refused(e: WriteError) -> Out<Reply> {
    match e {
        WriteError::Out(r) => Err(r),
        WriteError::Hub(e) => {
            let error = e.to_string();
            match e {
                hub::Error::Stale { reason, sha256 } => {
                    let (code, status) = if reason == "missing_base" {
                        ("base_required", StatusCode::BAD_REQUEST)
                    } else {
                        ("stale", StatusCode::CONFLICT)
                    };
                    Ok(Reply::status(
                        status,
                        json!({ "error": error, "code": code, "currentSha256": sha256 }),
                    ))
                }
                hub::Error::TooLarge { .. } => Ok(Reply::status(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({ "error": error, "code": "too_large" }),
                )),
                _ => Err(Refusal::Fail(Failure::internal(error))),
            }
        }
    }
}

fn normalize(t: &str) -> String {
    t.replace("\r\n", "\n").replace('\r', "\n")
}

fn host(e: impl std::fmt::Display) -> hub::Error {
    hub::Error::Host(e.to_string())
}

/// `spaces.noteMaxBytes`.
fn max_bytes(sp: &Sp<'_>) -> usize {
    // A whole number of bytes; a negative setting refuses everything.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let max = sp.number("spaces.noteMaxBytes", 114_688.0).max(0.0) as usize;
    max
}

/// `writeSpaceBody`: through the hub when the note is open, else one
/// conditional update on its sha with a revision, both under the note's
/// lock. `base_text` is what the writer read when it sends it.
#[allow(clippy::too_many_arguments)]
async fn write_body(
    sp: &Sp<'_>,
    docs: &Docs,
    s: &Space,
    id: &str,
    base_sha: &str,
    base_text: Option<&str>,
    next: &str,
    title: Option<&str>,
    origin: &Origin,
) -> Result<Written, WriteError> {
    // Every to-do marker names one line and one link (`writeSpaceBody`).
    let normalized;
    let mut next = next;
    if next.contains(MARKER) {
        normalized = note_lines::normalize_markers(
            &normalize(next),
            &note_lines::anchors_of(sp.db, id).await?,
        );
        next = &normalized;
    }
    // The text before this write: the to-dos of the lines it ticks follow.
    // ponytail: read just before the locked write, not under the lock as
    // Node's; a tick landing in between was reconciled by its own write
    // and is skipped here as already done.
    let before = live_note(sp.db, docs, s, id)
        .await?
        .map(|n| text(&n, "body").to_owned());
    let at = (sp.db, max_bytes(sp), false);
    let w = write_at(at, docs, s, id, base_sha, base_text, next, title, origin).await?;
    if let Some(before) = before.filter(|_| w.changed)
        && let Some(after) = live_note(sp.db, docs, s, id).await?
    {
        let member = s.principal();
        let who = note_lines::Who {
            user: &origin.user_id,
            on_behalf_of: origin.on_behalf_of_user_id.as_deref(),
        };
        let at = note_lines::TaskScope::Space(&member);
        let after = text(&after, "body");
        note_lines::reconcile(Some(sp.state), sp.db, at, id, (&before, after), who).await;
    }
    Ok(w)
}

/// [`write_body`] over `(db, spaces.noteMaxBytes, tick)`; `tick`: a to-do's
/// tick reaching its line (`mirror`), whose closed-note revision joins the
/// member's last tick revision (`insertTickRevision`).
#[allow(clippy::too_many_arguments)]
async fn write_at(
    (db, max, tick): (&PgPool, usize, bool),
    docs: &Docs,
    s: &Space,
    id: &str,
    base_sha: &str,
    base_text: Option<&str>,
    next: &str,
    title: Option<&str>,
    origin: &Origin,
) -> Result<Written, WriteError> {
    access(s, "write")?;
    let next = normalize(next);
    if next.len() > max {
        return Err(hub::Error::TooLarge {
            bytes: next.len(),
            max_bytes: max,
        }
        .into());
    }
    // The note opens or closes between the two attempts at most a few times.
    for _ in 0..3 {
        let closed = docs
            .write_closed(id, || {
                closed_write(
                    db,
                    s,
                    id,
                    base_sha,
                    base_text,
                    &next,
                    title,
                    origin,
                    (max, tick),
                )
            })
            .await?;
        if let Some(w) = closed {
            return Ok(w);
        }
        if note(db, s, id).await?.is_none() {
            return Err(host(format!("Note {id} not found for this user")).into());
        }
        if let Some(w) = docs
            .apply_external(id, base_sha, base_text, &next, origin)
            .await?
        {
            if let Some(title) = title {
                sqlx::query("UPDATE notes SET title = $2, updated_at = now() WHERE id = $1::uuid")
                    .bind(id)
                    .bind(title)
                    .execute(db)
                    .await
                    .map_err(host)?;
            }
            return Ok(Written {
                changed: w.changed,
                merged: w.merged,
                sha256: w.sha256,
                revision_id: w.revision_id,
            });
        }
    }
    Err(host("The note kept opening and closing during the write").into())
}

/// The closed-note half of [`write_body`], under the hub's note lock.
#[allow(clippy::too_many_arguments)]
async fn closed_write(
    db: &PgPool,
    s: &Space,
    id: &str,
    base_sha: &str,
    base_text: Option<&str>,
    next: &str,
    title: Option<&str>,
    origin: &Origin,
    (max, tick): (usize, bool),
) -> Result<Written, hub::Error> {
    let row = note(db, s, id)
        .await
        .map_err(|f| host(format!("{f:?}")))?
        .ok_or_else(|| host(format!("Note {id} not found for this user")))?;
    let (body, sha) = (text(&row, "body"), text(&row, "bodySha256"));
    let base = base_text
        .filter(|t| hub::sha256(t) == base_sha)
        .or_else(|| (base_sha == sha).then_some(body))
        .ok_or_else(|| hub::Error::Stale {
            reason: "unknown_base",
            sha256: sha.to_owned(),
        })?;
    // A stored body from before line endings were normalized merges as `\n`.
    let merged =
        merge3(&normalize(base), &normalize(body), next).ok_or_else(|| hub::Error::Stale {
            reason: "conflict",
            sha256: sha.to_owned(),
        })?;
    if merged.len() > max {
        return Err(hub::Error::TooLarge {
            bytes: merged.len(),
            max_bytes: max,
        });
    }
    if merged == body {
        if let Some(title) = title {
            sqlx::query("UPDATE notes SET title = $2, updated_at = now() WHERE id = $1::uuid")
                .bind(id)
                .bind(title)
                .execute(db)
                .await
                .map_err(host)?;
        }
        return Ok(Written {
            changed: false,
            merged: merged != next,
            sha256: sha.to_owned(),
            revision_id: None,
        });
    }
    if carries_template(&Value::String(merged.clone()))
        || title.is_some_and(|t| carries_template(&json!(t)))
    {
        return Err(host("A note may not carry a credential template"));
    }
    let new_sha = hub::sha256(&merged);
    let mut tx = db.begin().await.map_err(host)?;
    let written = sqlx::query(
        "UPDATE notes SET body = $4, body_sha256 = $5, title = COALESCE($6, title), updated_at = now()
         WHERE id = $1::uuid AND workspace_id = $2::uuid AND body_sha256 = $3",
    )
    .bind(id)
    .bind(&s.ws)
    .bind(sha)
    .bind(&merged)
    .bind(&new_sha)
    .bind(title)
    .execute(&mut *tx)
    .await
    .map_err(host)?;
    // Every writer of this front holds the note lock: a miss is Node's
    // write, or the row's deletion.
    if written.rows_affected() == 0 {
        return Err(hub::Error::Stale {
            reason: "unknown_base",
            sha256: sha.to_owned(),
        });
    }
    let revision = insert_revision(&mut tx, (s, id), (&merged, &new_sha), sha, origin, tick)
        .await
        .map_err(host)?;
    tx.commit().await.map_err(host)?;
    Ok(Written {
        changed: true,
        merged: merged != next,
        sha256: new_sha,
        revision_id: Some(revision),
    })
}

/// The revision of a closed note's write (`insertRevision`), or with
/// `tick` `insertTickRevision`: a run of one member's ticks over the text
/// the last one wrote, within `TICK_REVISION_WINDOW_MS`, is one revision.
async fn insert_revision(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    (s, id): (&Space, &str),
    (body, sha): (&str, &str),
    previous: &str,
    origin: &Origin,
    tick: bool,
) -> Result<String, sqlx::Error> {
    if tick && let Some(joined) = join_tick(tx, id, (body, sha), previous, origin).await? {
        return Ok(joined);
    }
    let kind = match origin.kind {
        RevisionKind::Live | RevisionKind::External => "external",
        RevisionKind::Restore => "restore",
        RevisionKind::Proposal => "proposal",
    };
    sqlx::query_scalar(
        "INSERT INTO note_revisions (note_id, workspace_id, body, body_sha256, authors,
           on_behalf_of_user_id, origin, restored_from, tick)
         VALUES ($1::uuid, $2::uuid, $3, $4, ARRAY[$5::uuid], $6::uuid, $7, $8::uuid, $9)
         RETURNING id::text",
    )
    .bind(id)
    .bind(&s.ws)
    .bind(body)
    .bind(sha)
    .bind(&origin.user_id)
    .bind(&origin.on_behalf_of_user_id)
    .bind(kind)
    .bind(&origin.restored_from)
    .bind(tick)
    .fetch_one(&mut **tx)
    .await
}

/// `insertTickRevision`'s join: the note's latest revision takes the tick
/// when it is the same member's tick revision of the text the tick was made
/// over (`previous`), less than `TICK_REVISION_WINDOW_MS` (10 min) old.
async fn join_tick(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    (body, sha): (&str, &str),
    previous: &str,
    origin: &Origin,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "WITH last AS (SELECT * FROM note_revisions WHERE note_id = $1::uuid ORDER BY created_at DESC LIMIT 1)
         UPDATE note_revisions r SET body = $2, body_sha256 = $3 FROM last
          WHERE r.id = last.id AND last.tick AND last.origin = 'external' AND last.body_sha256 = $4
            AND last.authors = ARRAY[$5::uuid] AND last.on_behalf_of_user_id IS NOT DISTINCT FROM $6::uuid
            AND last.created_at > now() - interval '10 minutes'
          RETURNING r.id::text",
    )
    .bind(id)
    .bind(body)
    .bind(sha)
    .bind(previous)
    .bind(&origin.user_id)
    .bind(&origin.on_behalf_of_user_id)
    .fetch_optional(&mut **tx)
    .await
}

/// The hub of a space request, or its reply: 401 anonymous.
macro_rules! space_or {
    ($state:expr, $p:expr) => {{
        if $p.user.is_none() {
            return Ok(not_authenticated());
        }
        let Some(docs) = crate::collab_host::docs(&$state).await else {
            return Err(Failure::internal(
                "space note route without a live document hub",
            ));
        };
        docs
    }};
}

/// `GET /api/notes/{id}/revisions` in a space.
pub(crate) async fn revisions(state: &AppState, p: &Principal, id: &str) -> Result<Reply, Failure> {
    space_or!(state, p);
    done(
        async {
            let sp = Sp::new(state).await?;
            let Some(s) = scope(&sp, p).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Not found"));
            };
            if note(sp.db, &s, id).await?.is_none() {
                return Ok(status(StatusCode::NOT_FOUND, "Note not found"));
            }
            let named = |col: &str| {
                format!("json_build_object('userId', {col}, 'username', (SELECT u.username FROM users u WHERE u.id = {col}))")
            };
            let list: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT json_build_object('id', r.id, 'createdAt', {created}, 'origin', r.origin,
                   'bodySha256', r.body_sha256, 'size', octet_length(r.body),
                   'authors', COALESCE((SELECT json_agg({author} ORDER BY x.ord)
                     FROM unnest(r.authors) WITH ORDINALITY x(a, ord)), '[]'::json),
                   'onBehalfOf', CASE WHEN r.on_behalf_of_user_id IS NULL THEN NULL ELSE {behalf} END,
                   'restoredFrom', r.restored_from)::text
                 FROM note_revisions r WHERE r.workspace_id = $1::uuid AND r.note_id = $2::uuid
                 ORDER BY r.created_at DESC LIMIT 100",
                created = iso("r.created_at"),
                author = named("x.a"),
                behalf = named("r.on_behalf_of_user_id"),
            )))
            .bind(&s.ws)
            .bind(id)
            .fetch_all(sp.db)
            .await?;
            Ok(Reply::ok(json!({ "revisions": rows(&list)? })))
        }
        .await,
    )
}

/// `getRevision`: the full row, or None for an id that is no uuid.
async fn revision(db: &PgPool, ws: &str, id: &str, rid: &str) -> Result<Option<Value>, Failure> {
    if !is_uuid(rid) {
        return Ok(None);
    }
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', r.id, 'noteId', r.note_id, 'workspaceId', r.workspace_id,
           'body', r.body, 'bodySha256', r.body_sha256, 'authors', r.authors,
           'onBehalfOfUserId', r.on_behalf_of_user_id, 'origin', r.origin,
           'restoredFrom', r.restored_from, 'tick', r.tick, 'createdAt', {})::text
         FROM note_revisions r
         WHERE r.id = $1::uuid AND r.workspace_id = $2::uuid AND r.note_id = $3::uuid LIMIT 1",
        iso("r.created_at")
    )))
    .bind(rid)
    .bind(ws)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&row.into_iter().collect::<Vec<_>>())?.pop())
}

/// `GET /api/notes/{id}/revisions/{revisionId}` in a space.
pub(crate) async fn one_revision(
    state: &AppState,
    p: &Principal,
    id: &str,
    rid: &str,
) -> Result<Reply, Failure> {
    space_or!(state, p);
    done(
        async {
            let sp = Sp::new(state).await?;
            let Some(s) = scope(&sp, p).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Not found"));
            };
            if note(sp.db, &s, id).await?.is_none() {
                return Ok(status(StatusCode::NOT_FOUND, "Note not found"));
            }
            Ok(match revision(sp.db, &s.ws, id, rid).await? {
                Some(r) => Reply::ok(json!({ "revision": r })),
                None => status(StatusCode::NOT_FOUND, "Revision not found"),
            })
        }
        .await,
    )
}

/// `POST /api/notes/{id}/revisions/{revisionId}/restore` in a space:
/// written as a new revision over the current (live) text.
pub(crate) async fn restore(
    state: &AppState,
    p: &Principal,
    id: &str,
    rid: &str,
) -> Result<Reply, Failure> {
    let docs = space_or!(state, p);
    done(
        async {
            let sp = Sp::new(state).await?;
            let Some(s) = scope(&sp, p).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Not found"));
            };
            let Some(rev) = revision(sp.db, &s.ws, id, rid).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Revision not found"));
            };
            let origin = Origin {
                user_id: s.user.clone(),
                kind: RevisionKind::Restore,
                on_behalf_of_user_id: None,
                restored_from: Some(text(&rev, "id").to_owned()),
            };
            let mut attempt = 0;
            loop {
                let Some(current) = live_note(sp.db, &docs, &s, id).await? else {
                    return Ok(status(StatusCode::NOT_FOUND, "Note not found"));
                };
                let (sha, body) = (text(&current, "bodySha256"), text(&current, "body"));
                match write_body(
                    &sp,
                    &docs,
                    &s,
                    id,
                    sha,
                    Some(body),
                    text(&rev, "body"),
                    None,
                    &origin,
                )
                .await
                {
                    Ok(w) => {
                        return Ok(Reply::ok(json!({
                            "revisionId": w.revision_id, "changed": w.changed, "sha256": w.sha256,
                        })));
                    }
                    // Someone typed into the same lines between the read and
                    // the write: read again (a restore always means "this text").
                    Err(WriteError::Hub(hub::Error::Stale { .. })) if attempt < 2 => attempt += 1,
                    Err(e) => return refused(e),
                }
            }
        }
        .await,
    )
}

/// `POST /api/notes/{id}/merge` in a space (body already validated).
pub(crate) async fn merge(
    state: &AppState,
    p: &Principal,
    id: &str,
    base: &str,
    next: &str,
) -> Result<Reply, Failure> {
    let docs = space_or!(state, p);
    done(
        async {
            let sp = Sp::new(state).await?;
            let Some(s) = scope(&sp, p).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Not found"));
            };
            if note(sp.db, &s, id).await?.is_none() {
                return Ok(status(StatusCode::NOT_FOUND, "Note not found"));
            }
            if base.len() > max_bytes(&sp) {
                return Ok(Reply::status(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({ "error": "The base text is larger than a space note can be", "code": "too_large" }),
                ));
            }
            let origin = Origin {
                user_id: s.user.clone(),
                kind: RevisionKind::External,
                on_behalf_of_user_id: None,
                restored_from: None,
            };
            match write_body(&sp, &docs, &s, id, &hub::sha256(base), Some(base), next, None, &origin).await {
                Ok(w) => Ok(Reply::ok(json!({
                    "changed": w.changed, "merged": w.merged, "sha256": w.sha256, "revisionId": w.revision_id,
                }))),
                Err(e) => refused(e),
            }
        }
        .await,
    )
}

/// A `note_edit_proposals` (`p`) row as Drizzle selects it.
fn proposal_json() -> String {
    format!(
        "json_build_object('id', p.id, 'noteId', p.note_id, 'workspaceId', p.workspace_id,
           'userId', p.user_id, 'sessionId', p.session_id, 'proposerKey', p.proposer_key,
           'agentId', p.agent_id, 'action', p.action, 'title', p.title, 'baseBody', p.base_body,
           'baseSha256', p.base_sha256, 'body', p.body, 'status', p.status,
           'decidedBy', p.decided_by, 'decidedAt', {}, 'createdAt', {}, 'updatedAt', {})::text",
        iso("p.decided_at"),
        iso("p.created_at"),
        iso("p.updated_at")
    )
}

/// `GET /api/notes/proposals?noteId&status` in a space (query validated).
pub(crate) async fn proposals(
    state: &AppState,
    p: &Principal,
    note_id: Option<&str>,
    status_filter: Option<&str>,
) -> Result<Reply, Failure> {
    space_or!(state, p);
    done(
        async {
            let sp = Sp::new(state).await?;
            let Some(s) = scope(&sp, p).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Not found"));
            };
            access(&s, "read")?;
            // A guest: the proposals of the notes their folders hold.
            let list: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {} FROM note_edit_proposals p
                 WHERE p.workspace_id = $1::uuid
                   AND ($3::uuid IS NULL OR p.note_id = $3::uuid)
                   AND ($4::text IS NULL OR p.status = $4)
                   AND ($2::text[] IS NULL OR p.note_id IN (SELECT n.id FROM notes n
                        WHERE n.workspace_id = $1::uuid AND {IN_FOLDERS}))
                 ORDER BY p.updated_at DESC LIMIT 100",
                proposal_json()
            )))
            .bind(&s.ws)
            .bind(&s.folders)
            .bind(note_id)
            .bind(status_filter)
            .fetch_all(sp.db)
            .await?;
            Ok(Reply::ok(json!({ "proposals": rows(&list)? })))
        }
        .await,
    )
}

async fn get_proposal(db: &PgPool, ws: &str, pid: &str) -> Result<Option<Value>, Failure> {
    if !is_uuid(pid) {
        return Ok(None);
    }
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM note_edit_proposals p WHERE p.id = $1::uuid AND p.workspace_id = $2::uuid LIMIT 1",
        proposal_json()
    )))
    .bind(pid)
    .bind(ws)
    .fetch_optional(db)
    .await?;
    Ok(rows(&row.into_iter().collect::<Vec<_>>())?.pop())
}

/// `pendingIn`.
async fn pending_in(db: &PgPool, ws: &str, pid: &str) -> Out<Value> {
    let Some(p) = get_proposal(db, ws, pid).await? else {
        return refuse("not_found", "Proposal not found");
    };
    if text(&p, "status") != "pending" {
        return refuse(
            "invalid_input",
            format!("This proposal is already {}", text(&p, "status")),
        );
    }
    Ok(p)
}

/// `p` still says what was read: `$1`–`$6` bound by [`bind_read`].
const AS_READ: &str = "p.id = $1::uuid AND p.workspace_id = $2::uuid AND p.status = 'pending'
   AND p.action = $3 AND p.title IS NOT DISTINCT FROM $4 AND p.base_sha256 = $5 AND p.body = $6";

fn bind_read<'q, O>(
    q: sqlx::query::QueryScalar<'q, sqlx::Postgres, O, sqlx::postgres::PgArguments>,
    s: &'q Space,
    p: &'q Value,
) -> sqlx::query::QueryScalar<'q, sqlx::Postgres, O, sqlx::postgres::PgArguments> {
    q.bind(text(p, "id"))
        .bind(&s.ws)
        .bind(text(p, "action"))
        .bind(p["title"].as_str())
        .bind(text(p, "baseSha256"))
        .bind(text(p, "body"))
}

/// Why `p` can no longer be decided as it was read.
async fn decided_meanwhile<T>(db: &PgPool, s: &Space, p: &Value) -> Out<T> {
    let now = get_proposal(db, &s.ws, text(p, "id")).await?;
    if now.is_some_and(|n| text(&n, "status") == "pending") {
        return refuse(
            "invalid_input",
            "The agent updated this proposal meanwhile; review it again",
        );
    }
    refuse("invalid_input", "This proposal was decided meanwhile")
}

/// Locks `p` while it still says what was read, until the returned
/// transaction ends: a concurrent decision (this front's or Node's
/// conditional update) waits for it and then finds it decided, so a reject
/// can no longer land between an accept's note write and its decision.
// ponytail: holds a second pool connection during the write; a per-proposal
// in-process lock if pool pressure ever shows up.
async fn claim(
    db: &PgPool,
    s: &Space,
    p: &Value,
) -> Out<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = db.begin().await?;
    let held: Option<i32> = bind_read(
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT 1 FROM note_edit_proposals p WHERE {AS_READ} FOR NO KEY UPDATE"
        ))),
        s,
        p,
    )
    .fetch_optional(&mut *tx)
    .await?;
    if held.is_none() {
        drop(tx);
        return decided_meanwhile(db, s, p).await;
    }
    Ok(tx)
}

/// `decide`: conditional on the proposal still saying what was read.
async fn decide<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    db: &PgPool,
    s: &Space,
    p: &Value,
    to: &str,
) -> Out<Value> {
    let row: Option<String> = bind_read(
        sqlx::query_scalar(AssertSqlSafe(format!(
            "UPDATE note_edit_proposals p SET status = $7, decided_by = $8::uuid,
               decided_at = date_trunc('milliseconds', clock_timestamp()),
               updated_at = date_trunc('milliseconds', clock_timestamp())
             WHERE {AS_READ}
             RETURNING {}",
            proposal_json()
        ))),
        s,
        p,
    )
    .bind(to)
    .bind(&s.user)
    .fetch_optional(exec)
    .await?;
    if let Some(decided) = rows(&row.into_iter().collect::<Vec<_>>())?.pop() {
        return Ok(decided);
    }
    decided_meanwhile(db, s, p).await
}

/// `proposalsChanged`: members with the note open hear how many of its
/// proposals are pending (`doc.proposals`). Never fails the decision.
async fn proposals_changed(sp: &Sp<'_>, ws: &str, note_id: &str) {
    let pending: Result<i64, _> = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT 1 FROM note_edit_proposals
           WHERE workspace_id = $1::uuid AND note_id = $2::uuid AND status = 'pending' LIMIT 100) x",
    )
    .bind(ws)
    .bind(note_id)
    .fetch_one(sp.db)
    .await;
    match pending {
        Ok(pending) => {
            if let Some(gw) = sp.gateway() {
                gw.publish_to_resource(
                    &format!("doc:{note_id}"),
                    &json!({ "type": "doc.proposals", "noteId": note_id, "spaceId": ws, "pending": pending }),
                );
            }
        }
        Err(err) => {
            tracing::error!(%err, workspace_id = ws, note_id, "Publishing an edit proposal change failed");
        }
    }
}

/// `POST /api/notes/proposals/{proposalId}/accept` in a space.
pub(crate) async fn accept(state: &AppState, p: &Principal, pid: &str) -> Result<Reply, Failure> {
    let docs = space_or!(state, p);
    done(
        async {
            let sp = Sp::new(state).await?;
            let Some(s) = scope(&sp, p).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Not found"));
            };
            access(&s, "write")?;
            // ponytail: Node's (note, session) lock is in-process; the agent
            // proposing here still runs in Node, so the proposal's row lock
            // and conditional decision are what keep an unreviewed body from
            // being accepted.
            pending_in(sp.db, &s.ws, pid).await?;
            let proposal = pending_in(sp.db, &s.ws, pid).await?;
            let note_id = text(&proposal, "noteId").to_owned();
            let mut tx = claim(sp.db, &s, &proposal).await?;
            let reply = accept_pending(&sp, &docs, &s, &proposal, &note_id, &mut tx).await;
            if reply.is_ok() {
                tx.commit().await?;
                proposals_changed(&sp, &s.ws, &note_id).await;
            }
            reply
        }
        .await,
    )
}

fn stale_view(decided: &Value, p: &Value, current: Option<&Value>) -> Reply {
    Reply::status(
        StatusCode::CONFLICT,
        json!({
            "status": "stale", "proposal": decided, "base": text(p, "baseBody"),
            "current": current.map_or("", |c| text(c, "body")), "proposed": text(p, "body"),
        }),
    )
}

async fn accept_pending(
    sp: &Sp<'_>,
    docs: &Docs,
    s: &Space,
    p: &Value,
    note_id: &str,
    tx: &mut sqlx::PgConnection,
) -> Out<Reply> {
    if text(p, "action") == "archive" {
        // Archived only while the note still says what the agent read.
        let archived = archive(sp, docs, s, note_id, Some(text(p, "baseSha256"))).await?;
        let decided = decide(
            &mut *tx,
            sp.db,
            s,
            p,
            if archived { "accepted" } else { "stale" },
        )
        .await?;
        if archived {
            return Ok(Reply::ok(json!({
                "status": "accepted", "proposal": decided, "revisionId": null, "merged": false,
            })));
        }
        let current = live_note(sp.db, docs, s, note_id).await?;
        return Ok(stale_view(&decided, p, current.as_ref()));
    }
    // A closed note's links, tags and index are refreshed here (an open
    // one's by the hub, on last leave).
    let before = if docs.is_open(note_id).await {
        None
    } else {
        live_note(sp.db, docs, s, note_id).await?
    };
    let origin = Origin {
        user_id: s.user.clone(),
        kind: RevisionKind::Proposal,
        on_behalf_of_user_id: Some(text(p, "userId").to_owned()),
        restored_from: None,
    };
    let title = p["title"].as_str().filter(|t| !t.is_empty());
    let write = write_body(
        sp,
        docs,
        s,
        note_id,
        text(p, "baseSha256"),
        Some(text(p, "baseBody")),
        text(p, "body"),
        title,
        &origin,
    )
    .await;
    match write {
        Ok(w) => {
            let decided = decide(&mut *tx, sp.db, s, p, "accepted").await?;
            if let Some(before) = before
                && w.changed
                && !docs.is_open(note_id).await
                && let Err(err) = super::notes_write::refresh_space_note(
                    Some(sp.state),
                    sp.db,
                    note_id,
                    &s.user,
                    text(&before, "body"),
                )
                .await
            {
                tracing::error!(
                    ?err,
                    note_id,
                    "Accepted edit proposal saved, but refreshing the note links and index failed"
                );
            }
            Ok(Reply::ok(json!({
                "status": "accepted", "proposal": decided, "revisionId": w.revision_id, "merged": w.merged,
            })))
        }
        Err(WriteError::Hub(hub::Error::Stale { .. })) => {
            let current = live_note(sp.db, docs, s, note_id).await?;
            let decided = decide(&mut *tx, sp.db, s, p, "stale").await?;
            Ok(stale_view(&decided, p, current.as_ref()))
        }
        Err(e) => refused(e),
    }
}

/// `POST /api/notes/proposals/{proposalId}/reject` in a space.
pub(crate) async fn reject(state: &AppState, p: &Principal, pid: &str) -> Result<Reply, Failure> {
    space_or!(state, p);
    done(
        async {
            let sp = Sp::new(state).await?;
            let Some(s) = scope(&sp, p).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Not found"));
            };
            access(&s, "write")?;
            pending_in(sp.db, &s.ws, pid).await?;
            let proposal = pending_in(sp.db, &s.ws, pid).await?;
            let decided = decide(sp.db, sp.db, &s, &proposal, "rejected").await?;
            proposals_changed(&sp, &s.ws, text(&decided, "noteId")).await;
            Ok(Reply::ok(json!({ "proposal": decided })))
        }
        .await,
    )
}

/// `NoteService.archive` in a space: pending edits saved first, editors
/// told; with `base_sha` only while the note still says that text.
async fn archive(
    sp: &Sp<'_>,
    docs: &Docs,
    s: &Space,
    id: &str,
    base_sha: Option<&str>,
) -> Out<bool> {
    access(s, "write")?;
    let db = sp.db;
    let archived = docs
        .flushed(id, || async {
            if let Some(base) = base_sha {
                let row = note(db, s, id).await.map_err(|f| host(format!("{f:?}")))?;
                if row.is_none_or(|r| text(&r, "bodySha256") != base) {
                    return Ok(false);
                }
            }
            let done = sqlx::query(AssertSqlSafe(format!(
                "UPDATE notes n SET archived_at = date_trunc('milliseconds', clock_timestamp()),
                   updated_at = date_trunc('milliseconds', clock_timestamp()),
                   frontmatter = CASE WHEN n.note_kind = 'lesson' THEN n.frontmatter - 'archivedBy' - 'mergedInto' ELSE n.frontmatter END
                 WHERE n.id = $3::uuid AND n.workspace_id = $1::uuid AND {IN_FOLDERS} AND n.archived_at IS NULL"
            )))
            .bind(&s.ws)
            .bind(&s.folders)
            .bind(id)
            .execute(db)
            .await
            .map_err(host)?;
            Ok(done.rows_affected() > 0)
        })
        .await
        .map_err(|e| Refusal::Fail(Failure::internal(e.to_string())))?;
    if archived {
        docs.close_note(id, false)
            .await
            .map_err(|e| Refusal::Fail(Failure::internal(e.to_string())))?;
    }
    Ok(archived)
}

/// `DELETE /api/notes/{id}?hard` in a space: archive, or (`hard=true`)
/// close the document and delete the note with its chunks and edges.
pub(crate) async fn remove(
    state: &AppState,
    p: &Principal,
    id: &str,
    hard: bool,
) -> Result<Reply, Failure> {
    let docs = space_or!(state, p);
    done(
        async {
            let sp = Sp::new(state).await?;
            let Some(s) = scope(&sp, p).await? else {
                return Err(Refusal::Fail(Failure::internal("space remove without a space")));
            };
            let ok = if hard {
                access(&s, "write")?;
                match note(sp.db, &s, id).await? {
                    None => false,
                    Some(n) => {
                        docs.close_note(id, true)
                            .await
                            .map_err(|e| Refusal::Fail(Failure::internal(e.to_string())))?;
                        super::notes_write::delete_chunks(sp.db, &n).await?;
                        super::notes_write::delete_edges(sp.db, id).await?;
                        sqlx::query(AssertSqlSafe(format!(
                            "DELETE FROM notes n WHERE n.id = $3::uuid AND n.workspace_id = $1::uuid AND {IN_FOLDERS}"
                        )))
                        .bind(&s.ws)
                        .bind(&s.folders)
                        .bind(id)
                        .execute(sp.db)
                        .await?
                        .rows_affected()
                            > 0
                    }
                }
            } else {
                archive(&sp, &docs, &s, id, None).await?
            };
            if !ok {
                return Ok(status(StatusCode::NOT_FOUND, "Note not found"));
            }
            Ok(Reply::ok(json!({ "deleted": true, "hard": hard })))
        }
        .await,
    )
}

// ── a to-do's tick reaching its line ────────────────────────────────────

/// The space note scope a task write ticks note lines in (`syncNoteLines`
/// of core/tasks/note-links.ts), when this front's hub owns the space's
/// notes.
pub(crate) struct LineWriter {
    docs: Arc<Docs>,
    max: usize,
    space: Space,
}

impl LineWriter {
    /// The note scope of `user` acting in space `ws` with `role`; a guest's
    /// `folders` in slug form (None: a member).
    pub(crate) fn new(
        sp: &Sp<'_>,
        docs: Arc<Docs>,
        (ws, user, role, archived): (&str, &str, &str, bool),
        folders: Option<Vec<String>>,
    ) -> Self {
        Self {
            docs,
            max: max_bytes(sp),
            space: Space {
                ws: ws.to_owned(),
                user: user.to_owned(),
                role: role.to_owned(),
                archived,
                folders,
            },
        }
    }

    /// `NoteService.getById` in this note scope: an open note reads as its
    /// live text. None for a note the scope does not reach.
    pub(crate) async fn read(&self, db: &PgPool, note_id: &str) -> Result<Option<Value>, Failure> {
        if !is_uuid(note_id) {
            return Ok(None);
        }
        live_note(db, &self.docs, &self.space, note_id).await
    }

    /// `writeNoteBody(scope, note, change, { mirror: true })` in the space:
    /// the live text (or the stored one) changed and merged in; a stale
    /// write reads again (five tries). Whether it wrote; a note gone, or a
    /// change that leaves the text as it is, writes nothing.
    pub(crate) async fn write(
        &self,
        db: &PgPool,
        note_id: &str,
        change: impl Fn(&str) -> Option<String>,
    ) -> Result<bool, Failure> {
        let origin = Origin {
            user_id: self.space.user.clone(),
            kind: RevisionKind::External,
            on_behalf_of_user_id: None,
            restored_from: None,
        };
        for attempt in 0..5 {
            let Some(n) = live_note(db, &self.docs, &self.space, note_id).await? else {
                return Ok(false);
            };
            let (body, sha) = (text(&n, "body"), text(&n, "bodySha256"));
            let Some(next) = change(body).filter(|next| next != body) else {
                return Ok(false);
            };
            // `writeSpaceBody`: line endings, then every marker one line and one link.
            let mut next = normalize(&next);
            if next.contains(MARKER) {
                next = note_lines::normalize_markers(
                    &next,
                    &note_lines::anchors_of(db, note_id).await?,
                );
            }
            let at = (db, self.max, true);
            match write_at(
                at,
                &self.docs,
                &self.space,
                note_id,
                sha,
                Some(body),
                &next,
                None,
                &origin,
            )
            .await
            {
                Ok(_) => return Ok(true),
                Err(WriteError::Hub(hub::Error::Stale { .. })) if attempt < 4 => {}
                Err(WriteError::Hub(e)) => return Err(Failure::internal(e.to_string())),
                Err(WriteError::Out(Refusal::Fail(f))) => return Err(f),
                Err(WriteError::Out(_)) => {
                    return Err(Failure::internal("The space note write was refused"));
                }
            }
        }
        Ok(false)
    }
}

// ── the other note routes' space side ────────────────────────────────────

/// The space note scope of `p` (`noteRepos(principal).noteScope` of a
/// space principal); None for a personal request.
pub(crate) async fn of(state: &AppState, p: &Principal) -> Result<Option<Space>, Failure> {
    if !in_space(p) {
        return Ok(None);
    }
    let failed = |r: Refusal| match r {
        Refusal::Fail(f) => f,
        Refusal::Space(code, message) => Failure::internal(format!("{code}: {message}")),
        Refusal::Reply(_) => Failure::internal("space note scope"),
    };
    let sp = Sp::new(state).await.map_err(failed)?;
    scope(&sp, p).await.map_err(failed)
}

/// `withLive`: a space note open in an editor reads as its live text.
pub(crate) async fn with_live(state: &AppState, note: &mut Value) {
    let Some(docs) = crate::collab_host::docs(state).await else {
        return;
    };
    let Some(id) = note.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    if let Some(live) = docs.read_live(&id).await {
        note["body"] = json!(live.text);
        note["bodySha256"] = json!(live.sha256);
    }
}

/// `writeSpaceBody(scope, id, { base, next, origin })`: the writer's change
/// merged into the live or stored text, or the refusal's reply
/// (`liveWriteError`: 400 `base_required`, 409 `stale`, 413 `too_large`,
/// a role's `SpaceError`).
pub(crate) async fn write_text(
    state: &AppState,
    s: &Space,
    id: &str,
    (base_sha, base_text): (&str, Option<&str>),
    next: &str,
    origin: &Origin,
) -> Result<Result<Written, Reply>, Failure> {
    let Some(docs) = crate::collab_host::docs(state).await else {
        return Err(Failure::internal(
            "space note write without a live document hub",
        ));
    };
    let sp = match Sp::new(state).await {
        Ok(sp) => sp,
        Err(r) => return done(Err(r)).map(Err),
    };
    match write_body(&sp, &docs, s, id, base_sha, base_text, next, None, origin).await {
        Ok(w) => Ok(Ok(w)),
        Err(e) => done(refused(e)).map(Err),
    }
}

/// `hub.exclusive(id, open => open ? hub.appendLocked(...) : null)`: the
/// line appended at the end of an open note's live text; None when the
/// note is closed (the caller saves it instead).
pub(crate) async fn append_open(
    state: &AppState,
    id: &str,
    line: &str,
    origin: &Origin,
) -> Result<Result<Option<(String, String)>, Reply>, Failure> {
    let Some(docs) = crate::collab_host::docs(state).await else {
        return Ok(Ok(None));
    };
    let line = line.to_owned();
    match docs
        .append_with(
            id,
            move |current| {
                if current.is_empty() || current.ends_with('\n') {
                    line
                } else {
                    format!("\n{line}")
                }
            },
            origin,
        )
        .await
    {
        Ok(w) => Ok(Ok(w.map(|w| (w.text, w.sha256)))),
        Err(e) => done(refused(WriteError::Hub(e))).map(Err),
    }
}

/// The space note lines `s` writes through this front's hub (none without one).
pub(crate) async fn lines_of(state: &AppState, s: &Space) -> Option<LineWriter> {
    let docs = crate::collab_host::docs(state).await?;
    let sp = Sp::new(state).await.ok()?;
    Some(LineWriter {
        docs,
        max: max_bytes(&sp),
        space: s.clone(),
    })
}

/// `spaces.noteMaxBytes` of the request's settings.
pub(crate) async fn note_max_bytes(state: &AppState) -> Result<usize, Failure> {
    match Sp::new(state).await {
        Ok(sp) => Ok(max_bytes(&sp)),
        Err(Refusal::Fail(f)) => Err(f),
        Err(_) => Err(Failure::internal("space settings")),
    }
}

/// `NoteTooLargeError` as `liveWriteError` answers it.
pub(crate) fn too_large(bytes: usize, max_bytes: usize) -> Reply {
    let e = hub::Error::TooLarge { bytes, max_bytes };
    Reply::status(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!({ "error": e.to_string(), "code": "too_large" }),
    )
}

/// `StaleWriteError('missing_base')` as `liveWriteError` answers it.
pub(crate) fn base_required(current: &str) -> Reply {
    let e = hub::Error::Stale {
        reason: "missing_base",
        sha256: current.to_owned(),
    };
    Reply::status(
        StatusCode::BAD_REQUEST,
        json!({ "error": e.to_string(), "code": "base_required", "currentSha256": current }),
    )
}

/// Is this request a space request these routes answer?
pub(crate) fn in_space(p: &Principal) -> bool {
    matches!(p.workspace, Some(Workspace::Shared { .. }))
}

/// Route adapters, for [`crate::lib`]'s registrations.
pub(crate) mod handlers {
    use super::{
        AppState, Arc, Bytes, Extension, Failure, Path, Principal, RawQuery, Reply, State,
    };

    pub(crate) async fn restore(
        State(state): State<Arc<AppState>>,
        Extension(p): Extension<Principal>,
        Path((id, rid)): Path<(String, String)>,
    ) -> Result<Reply, Failure> {
        if super::in_space(&p) {
            return super::restore(&state, &p, &id, &rid).await;
        }
        Ok(crate::routes::notes::revisions(&p))
    }

    pub(crate) async fn accept(
        State(state): State<Arc<AppState>>,
        Extension(p): Extension<Principal>,
        Path(pid): Path<String>,
    ) -> Result<Reply, Failure> {
        if super::in_space(&p) {
            return super::accept(&state, &p, &pid).await;
        }
        Ok(crate::routes::notes::revisions(&p))
    }

    pub(crate) async fn reject(
        State(state): State<Arc<AppState>>,
        Extension(p): Extension<Principal>,
        Path(pid): Path<String>,
    ) -> Result<Reply, Failure> {
        if super::in_space(&p) {
            return super::reject(&state, &p, &pid).await;
        }
        Ok(crate::routes::notes::revisions(&p))
    }

    pub(crate) async fn revisions(
        State(state): State<Arc<AppState>>,
        Extension(p): Extension<Principal>,
        Path(id): Path<String>,
    ) -> Result<Reply, Failure> {
        if super::in_space(&p) {
            return super::revisions(&state, &p, &id).await;
        }
        Ok(crate::routes::notes::revisions(&p))
    }

    pub(crate) async fn one_revision(
        State(state): State<Arc<AppState>>,
        Extension(p): Extension<Principal>,
        Path((id, rid)): Path<(String, String)>,
    ) -> Result<Reply, Failure> {
        if super::in_space(&p) {
            return super::one_revision(&state, &p, &id, &rid).await;
        }
        Ok(crate::routes::notes::revisions(&p))
    }

    pub(crate) async fn proposals(
        State(state): State<Arc<AppState>>,
        Extension(p): Extension<Principal>,
        RawQuery(raw): RawQuery,
    ) -> Result<Reply, Failure> {
        let q = crate::routes::notifications::query_map(raw.as_deref());
        if super::in_space(&p) {
            // The query schema first, as for the personal scope.
            crate::routes::notes::proposals(&p, raw.as_deref())?;
            return super::proposals(
                &state,
                &p,
                q.get("noteId").map(String::as_str),
                q.get("status").map(String::as_str),
            )
            .await;
        }
        crate::routes::notes::proposals(&p, raw.as_deref())
    }

    pub(crate) async fn merge(
        State(state): State<Arc<AppState>>,
        Extension(p): Extension<Principal>,
        Path(id): Path<String>,
        bytes: Bytes,
    ) -> Result<Reply, Failure> {
        let personal = crate::routes::notes::merge(&p, &bytes)?;
        if !super::in_space(&p) {
            return Ok(personal);
        }
        let b = crate::routes::notes::body_object(&bytes)?;
        let s = |k: &str| {
            b.get(k)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
        };
        super::merge(&state, &p, &id, s("base"), s("text")).await
    }
}
