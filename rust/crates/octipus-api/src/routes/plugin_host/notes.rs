//! `notes:read` / `notes:write` of src/api/routes/plugin-host.ts:
//! `contentRepos(principal).notes.list` and `NoteService.save` (create-only),
//! personal or in the space the call ran in. A new note's to-do markers are
//! normalized as `NoteService.save` does (`normalizeMarkers` against no
//! known anchors: a new note links no to-do yet).

use std::collections::HashSet;

use axum::body::Bytes;
use axum::extract::RawQuery;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Map, Value, json};

use super::authz::{Authorized, Host, Out, laundering_refusal, run};
use super::tasks::{body_of, invalid, query_of, space_refusal};
use super::validate as v;
use crate::pipeline::{Failure, Workspace};
use crate::routes::notes_write::{self, MARKER, Refused, SaveInput};
use crate::routes::spaces::{self, Membership, Refusal, Sp};
use crate::routes::tasks::note_lines;

/// The note as `noteView` hands it over.
const VIEW: &str = r#"json_build_object('id', n.id, 'slug', n.slug, 'title', n.title, 'body', n.body,
    'tags', coalesce(to_json(n.tags), '[]'::json), 'kind', coalesce(n.note_kind, 'note'),
    'updatedAt', to_char(n.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// `NoteRepository.list`'s order and filters after the scope's `owner`.
const LIST_TAIL: &str = "AND ($3::text IS NULL OR $3 = ANY(n.tags)) AND n.archived_at IS NULL
    ORDER BY n.pinned DESC, (n.note_kind = 'lesson' OR 'session-learning' = ANY(n.tags)) ASC,
      n.updated_at DESC, n.id DESC
    LIMIT $4";

/// `owner(scope)` of a space: its notes, a guest's in their folders (`$2`, null: everyone's).
const SPACE_OWNER: &str = "n.workspace_id = $1::uuid AND ($2::text[] IS NULL OR EXISTS
    (SELECT 1 FROM unnest($2::text[]) f WHERE n.slug = f OR starts_with(n.slug, f || '/')))";

fn sp_failure(r: Refusal) -> Failure {
    match r {
        Refusal::Fail(f) => f,
        _ => Failure::internal("plugin-host: space context"),
    }
}

/// A guest's note folders in slug form (`guestNoteFolders`); None for a member.
async fn guest_folders(a: &Authorized, sp: &Sp<'_>) -> Result<Option<Vec<String>>, Failure> {
    let Workspace::Shared { id, role, .. } = &a.principal.workspace else {
        return Ok(None);
    };
    if role != "guest" {
        return Ok(None);
    }
    let scope = spaces::membership_of(sp, &a.principal.user_id, id)
        .await
        .map_err(sp_failure)?
        .and_then(|m| m.scope)
        .unwrap_or_default();
    let mut folders: Vec<String> = vec![];
    for f in scope.folders {
        let f = octipus_rag::slugify(&f);
        if !f.is_empty() && !folders.contains(&f) {
            folders.push(f);
        }
    }
    Ok(Some(folders))
}

/// `GET /plugin-host/notes`.
pub(crate) async fn notes_list(h: Host, RawQuery(q): RawQuery) -> Response {
    let Some(q) = query_of(q.as_deref(), v::notes_query) else {
        return invalid();
    };
    let state = std::sync::Arc::clone(&h.state);
    run(
        &h,
        "notes.list",
        Some("notes:read"),
        false,
        |a| async move {
            let limit = q
                .get("limit")
                .and_then(Value::as_str)
                .map_or(Some(50.0), crate::routes::notifications::js_parse_int)
                .filter(|n| *n != 0.0)
                .unwrap_or(50.0)
                .clamp(1.0, 100.0);
            #[allow(clippy::cast_possible_truncation)]
            let limit = limit as i64;
            let tag = q
                .get("tag")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty());
            let notes: Vec<String> = if a.principal.is_shared() {
                let sp = Sp::new(&state).await.map_err(sp_failure)?;
                let folders = guest_folders(&a, &sp).await?;
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT {VIEW} FROM notes n WHERE {SPACE_OWNER} {LIST_TAIL}"
                )))
                .bind(a.principal.workspace_id())
                .bind(folders)
                .bind(tag)
                .bind(limit)
                .fetch_all(&a.db)
                .await?
            } else {
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT {VIEW} FROM notes n WHERE {} {LIST_TAIL}",
                    crate::routes::notes::PERSONAL
                )))
                .bind(&a.principal.user_id)
                .bind(a.principal.workspace_id())
                .bind(tag)
                .bind(limit)
                .fetch_all(&a.db)
                .await?
            };
            let notes = notes
                .iter()
                .map(|n| serde_json::from_str(n))
                .collect::<Result<Vec<Value>, _>>()
                .map_err(|e| Failure::internal(e.to_string()))?;
            Ok(Out::ok(json!({ "notes": notes })))
        },
    )
    .await
}

fn exists() -> Out {
    // Node sets no audit code on this refusal.
    super::tasks::answer(
        StatusCode::CONFLICT,
        json!({ "error": "A note with this title already exists", "code": "exists" }),
    )
}

/// `NoteService.save` of a new note in the call's space (`createOnly`).
async fn create_in_space(
    a: &Authorized,
    sp: &Sp<'_>,
    (title, body, tags, frontmatter): (&str, &str, &[String], &Map<String, Value>),
) -> Result<Out, Failure> {
    let Workspace::Shared { id, role, archived } = &a.principal.workspace else {
        return Err(Failure::internal("plugin-host: not a space"));
    };
    // `assertNoteAccess(scope, 'write')`.
    if *archived {
        return Ok(space_refusal("archived", "This space is archived".into()));
    }
    let member = Membership {
        role: role.clone(),
        scope: None,
        remote: None,
    };
    if let Err(Refusal::Space(code, message)) = spaces::require_can(Some(member), "write") {
        return Ok(space_refusal(code, message));
    }
    // `assertSpaceNoteSize` (`NoteTooLargeError`: thrown, the request fails).
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let max = sp.number("spaces.noteMaxBytes", 114_688.0).max(0.0) as usize;
    if normalized.len() > max {
        return Err(Failure::internal(format!(
            "plugin-host notes.create: note of {} bytes over spaces.noteMaxBytes {max}",
            normalized.len()
        )));
    }
    let made = notes_write::create_in_space(
        &a.db,
        (id, &a.principal.user_id),
        title,
        title,
        &normalized,
        (tags, frontmatter),
        a.grant.content(),
    )
    .await?;
    match made {
        Ok(note_id) => {
            let slug: Option<String> =
                sqlx::query_scalar("SELECT slug FROM notes WHERE id = $1::uuid")
                    .bind(&note_id)
                    .fetch_optional(&a.db)
                    .await?;
            Ok(Out::ok(json!({ "id": note_id, "slug": slug })))
        }
        Err(Refused::Exists { .. }) => Ok(exists()),
        Err(_) => Err(Failure::internal(
            "notes.create: the note service refused the save",
        )),
    }
}

/// `POST /plugin-host/notes`.
pub(crate) async fn notes_create(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::notes_create) else {
        return invalid();
    };
    let state = std::sync::Arc::clone(&h.state);
    run(
        &h,
        "notes.create",
        Some("notes:write"),
        false,
        |a| async move {
            if let Some(refusal) = laundering_refusal(&a.grant, "notes") {
                return Ok(refusal);
            }
            let text = |k: &str| b.get(k).and_then(Value::as_str);
            let title = text("title").unwrap_or_default();
            let tags: Vec<String> = b
                .get("tags")
                .and_then(Value::as_array)
                .map(|t| {
                    t.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut frontmatter = Map::new();
            frontmatter.insert("source".into(), format!("plugin:{}", a.grant.plugin).into());
            if a.principal.is_shared() {
                let sp = Sp::new(&state).await.map_err(sp_failure)?;
                let body = text("body").unwrap_or_default();
                return create_in_space(&a, &sp, (title, body, &tags, &frontmatter)).await;
            }
            // A new note links no to-do: every marker comes off its line.
            let raw = text("body").unwrap_or_default();
            let body = if raw.contains(MARKER) {
                note_lines::normalize_markers(raw, &HashSet::new())
            } else {
                raw.to_owned()
            };
            let input = SaveInput {
                title,
                body: Some(&body),
                tags,
                frontmatter: Some(frontmatter),
                create_only: true,
                carries: a.grant.content(),
                ..SaveInput::default()
            };
            let scope = notes_write::Scope {
                user: &a.principal.user_id,
                ws: Some(a.principal.workspace_id()),
            };
            match notes_write::save(&a.db, scope, input).await? {
                Ok(saved) => Ok(Out::ok(json!({
                    "id": saved.note.get("id"),
                    "slug": saved.note.get("slug"),
                }))),
                Err(Refused::Exists { .. }) => Ok(exists()),
                Err(_) => Err(Failure::internal(
                    "notes.create: the note service refused the save",
                )),
            }
        },
    )
    .await
}
