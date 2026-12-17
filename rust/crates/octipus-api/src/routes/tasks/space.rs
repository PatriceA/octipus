//! Task writes in a shared space under the dark switch (plan item 3j-3b-8f):
//! the space `RepoScope` of src/db/repositories/space.ts as `TaskRepo`
//! (src/db/repositories/scoped.ts) applies it — every member's tasks of the
//! space, a guest's those of their rooms, `can()` per role, a member as the
//! only assignee — and the team surface of src/core/tasks/team.ts:
//! `taskChanged` (`task.changed { taskId, workspaceId }` to `space:<id>`)
//! and `notifyAssigned`.
//!
//! The note links are written here too (`linkNote`, `unlinkNote`, a to-do
//! made with a link, in the space's note scope), and the tick of a to-do's
//! note line goes through this front's live document hub
//! ([`crate::routes::notes_space::LineWriter`]) once it owns the space's
//! notes. While Node owns them, a line tick is Node's, called as the caller
//! ([`node_heal`]): Rust cannot merge into a document Node holds open. A
//! note made for a to-do is new, so no document holds it: it is saved here
//! ([`crate::routes::notes_write::create_in_space`]).
//! Node keeps in a space ([`super::node_scope`]) only the reads and the
//! quick-add parse.

use std::collections::HashSet;

use axum::http::Method;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::tool::{Fail, R};
use crate::AppState;
use crate::gateway::Gateway;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Workspace};
use crate::proxy::Caller;
use crate::routes::notes_space::LineWriter;
use crate::routes::rooms::event_message;
use crate::routes::spaces::{self, Membership, Read, Refusal, Sp};

/// A guest's reach (S6): room ids, and note folders in slug form.
struct Guest {
    rooms: Vec<String>,
    folders: Vec<String>,
}

/// The space a task request acts in, read once per request.
pub(super) struct SpaceScope {
    pub(super) id: String,
    role: String,
    archived: bool,
    /// `federationHosts()`: whether remote members may act (`getMembership`).
    hosts: bool,
    /// None for a member.
    guest: Option<Guest>,
    /// The space's note lines, when this front's hub owns its notes.
    lines: Option<LineWriter>,
}

/// A space refusal as the task code throws it.
fn thrown(r: Refusal) -> Fail {
    match r {
        Refusal::Space(code, message) => Fail::Space(code, message),
        Refusal::Fail(f) => f.into(),
        Refusal::Reply(_) => Fail::Db("unexpected space reply".into()),
    }
}

impl SpaceScope {
    /// `spaceContextOf`: the space of a principal acting in one; None for a
    /// personal request. A guest's scope is read from their membership; a
    /// membership gone meanwhile reaches nothing (fail closed).
    pub(super) async fn of(state: &AppState, p: &Principal) -> Result<Option<Self>, Failure> {
        let (Some(user), Some(Workspace::Shared { id, role, archived })) = (&p.user, &p.workspace)
        else {
            return Ok(None);
        };
        let failed = |r: Refusal| match r {
            Refusal::Fail(f) => f,
            _ => Failure::internal("space context"),
        };
        let sp = Sp::new(state).await.map_err(failed)?;
        let guest = if role == "guest" {
            let scope = spaces::membership_of(&sp, &user.id, id)
                .await
                .map_err(failed)?
                .and_then(|m| m.scope)
                .unwrap_or_default();
            let mut folders: Vec<String> = vec![];
            for f in scope.folders {
                let f = octipus_rag::slugify(&f);
                if !f.is_empty() && !folders.contains(&f) {
                    folders.push(f);
                }
            }
            // Ids only: they are spelled into the SQL of [`Self::rows`].
            let rooms = scope.rooms.into_iter().filter(|r| is_uuid(r)).collect();
            Some(Guest { rooms, folders })
        } else {
            None
        };
        // The hub writes space notes only once it owns them (`space_notes`:
        // notes and gateway dark); before, Node's hub may hold them open.
        let owns = state
            .native
            .as_ref()
            .is_some_and(|n| n.space_notes.get().is_some());
        let docs = if owns {
            crate::collab_host::docs(state).await
        } else {
            None
        };
        let lines = docs.map(|docs| {
            let folders = guest.as_ref().map(|g| g.folders.clone());
            LineWriter::new(&sp, docs, (id, &user.id, role, *archived), folders)
        });
        Ok(Some(Self {
            id: id.clone(),
            role: role.clone(),
            archived: *archived,
            hosts: sp.hosts(),
            guest,
            lines,
        }))
    }

    /// `rows(t)` on alias `a` (`$2` is the space): the space's tasks, or a
    /// guest's — those raised from one of their rooms (`guestTaskFilter`).
    pub(super) fn rows(&self, a: &str) -> String {
        let shared = format!("{a}.workspace_id = $2::uuid AND $1::uuid IS NOT NULL");
        match &self.guest {
            None => shared,
            Some(g) if g.rooms.is_empty() => format!("{shared} AND FALSE"),
            Some(g) => {
                let rooms: Vec<String> = g.rooms.iter().map(|r| format!("'{r}'")).collect();
                format!(
                    "{shared} AND ({a}.source_ref ->> 'sessionId') IN ({})",
                    rooms.join(", ")
                )
            }
        }
    }

    /// `listRows()` on `task_lists` alias `a`: a guest reaches none.
    pub(super) fn lists(&self, a: &str) -> String {
        if self.guest.is_some() {
            "$1::uuid IS NOT NULL AND $2::uuid IS NOT NULL AND FALSE".into()
        } else {
            format!("{a}.workspace_id = $2::uuid AND $1::uuid IS NOT NULL")
        }
    }

    /// A guest's note folders (null: every note of the space).
    pub(super) fn folders(&self) -> Option<&[String]> {
        self.guest.as_ref().map(|g| g.folders.as_slice())
    }

    /// Where the to-dos' note lines are written; None while Node's hub owns them.
    pub(super) fn lines(&self) -> Option<&LineWriter> {
        self.lines.as_ref()
    }

    /// `assertSpaceCan`: nothing but reads in an archived space, then the
    /// role's grant.
    pub(super) fn can(&self, action: &str) -> R<()> {
        if self.archived && action != "read" {
            return Err(Fail::Space("archived", "This space is archived".into()));
        }
        let member = Membership {
            role: self.role.clone(),
            scope: None,
            remote: None,
        };
        spaces::require_can(Some(member), action)
            .map(|_| ())
            .map_err(thrown)
    }

    /// `checkAssignee` in a space: a member who is not a guest, never a role
    /// or a node.
    pub(super) async fn check_assignee(
        &self,
        db: &PgPool,
        kind: Option<&str>,
        reference: Option<&str>,
    ) -> R<()> {
        let Some(kind) = kind.filter(|k| !k.is_empty()) else {
            return Ok(());
        };
        if kind != "user" {
            return Err(Fail::Space(
                "invalid_input",
                "A space task is assigned to a member, never to a role or a node".into(),
            ));
        }
        let member = match reference.filter(|r| !r.is_empty()) {
            Some(r) => self.member(db, r).await?,
            None => None,
        };
        if member.is_none_or(|m| m.role == "guest") {
            return Err(Fail::Space(
                "invalid_input",
                "The assignee is not a member of this space".into(),
            ));
        }
        Ok(())
    }

    /// `getMembership(user, space)`.
    async fn member(&self, db: &PgPool, user: &str) -> R<Option<Membership>> {
        let mut c = db.acquire().await?;
        spaces::membership(&mut c, self.hosts, user, &self.id, Read::default())
            .await
            .map_err(thrown)
    }

    /// `publishTaskChanged`: the event alone, a failure logged. `deleted`:
    /// the deleted row's `sourceRef` (the row itself is gone).
    pub(super) async fn changed(
        &self,
        db: &PgPool,
        gw: Option<&Gateway>,
        task: &str,
        deleted: Option<&Value>,
    ) {
        let Some(gw) = gw else { return };
        if let Err(err) = task_changed(db, gw, &self.id, task, deleted).await {
            tracing::error!(%err, workspace_id = self.id, task_id = task, "task.changed not published");
        }
    }

    /// `afterSpaceTaskWrite`: the event, then the notice when the task was
    /// assigned to someone new by `actor`. A failure is logged, never undoes
    /// the write.
    pub(super) async fn after_write(
        &self,
        db: &PgPool,
        gw: Option<&Gateway>,
        (row, previous): (&Value, Option<&Value>),
        actor: &str,
    ) {
        let user_ref = |r: &Value| {
            (r.get("assigneeKind").and_then(Value::as_str) == Some("user"))
                .then(|| r.get("assigneeRef").and_then(Value::as_str))
                .flatten()
                .filter(|a| !a.is_empty())
                .map(str::to_owned)
        };
        let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
        self.changed(db, gw, id, None).await;
        let assignee = user_ref(row);
        if let Some(assignee) = assignee.filter(|a| previous.and_then(user_ref).as_ref() != Some(a))
        {
            let title = row.get("title").and_then(Value::as_str).unwrap_or_default();
            if let Err(err) = self
                .notify_assigned(db, (id, title), &assignee, actor)
                .await
            {
                tracing::error!(err = %err.message(), workspace_id = self.id, task_id = id, "Space task follow-up failed");
            }
        }
    }

    /// `notifyAssigned`: a `task_assigned` notice filed under the space,
    /// unless the assignee assigned it themselves or is no longer a member
    /// who may see it (a guest).
    async fn notify_assigned(
        &self,
        db: &PgPool,
        (task, title): (&str, &str),
        assignee: &str,
        actor: &str,
    ) -> R<()> {
        if assignee == actor {
            return Ok(());
        }
        if self
            .member(db, assignee)
            .await?
            .is_none_or(|m| m.role == "guest")
        {
            return Ok(());
        }
        let actor_name = {
            let mut c = db.acquire().await?;
            spaces::display_names(&mut c, &[actor.to_owned()])
                .await
                .map_err(thrown)?
                .into_iter()
                .find(|(id, _)| id == actor)
                .map_or_else(|| "A member".to_owned(), |(_, name)| name)
        };
        // `getSpace(assignee)`: a space gone meanwhile throws.
        let name: Option<String> = sqlx::query_scalar(
            "SELECT name FROM workspaces WHERE id = $1::uuid AND kind = 'shared'",
        )
        .bind(&self.id)
        .fetch_optional(db)
        .await?;
        let Some(name) = name else {
            return Err(Fail::Space("not_found", "Space not found".into()));
        };
        sqlx::query(
            "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
             VALUES ($1::uuid, $2::uuid, 'task_assigned', $3, $4, $5::jsonb) ON CONFLICT DO NOTHING",
        )
        .bind(assignee)
        .bind(&self.id)
        .bind(format!("{actor_name} assigned you a task in {name}"))
        .bind(title)
        .bind(json!({ "taskId": task, "assignedBy": actor }).to_string())
        .execute(db)
        .await?;
        Ok(())
    }
}

/// `taskChanged`: to the space's current members' connections subscribed to
/// `space:<id>`, and of guests only those whose rooms raised the task.
async fn task_changed(
    db: &PgPool,
    gw: &Gateway,
    ws: &str,
    task: &str,
    deleted: Option<&Value>,
) -> Result<(), sqlx::Error> {
    let members: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT user_id::text, role, scope::text FROM workspace_members WHERE workspace_id = $1::uuid",
    )
    .bind(ws)
    .fetch_all(db)
    .await?;
    let source: Option<Value> = if !members.iter().any(|m| m.1 == "guest") {
        None
    } else if let Some(d) = deleted {
        Some(d.clone())
    } else {
        // A task gone meanwhile reaches no guest.
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT source_ref::text FROM tasks WHERE id = $1::uuid AND workspace_id = $2::uuid LIMIT 1",
        )
        .bind(task)
        .bind(ws)
        .fetch_optional(db)
        .await?
        .map(|s| s.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null))
    };
    let session = source
        .as_ref()
        .and_then(|s| s.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_lowercase);
    let told: HashSet<String> = members
        .into_iter()
        .filter(|(_, role, scope)| {
            if role != "guest" {
                return true;
            }
            let stored = scope.as_deref().and_then(|s| serde_json::from_str(s).ok());
            let scope = spaces::stored_guest_scope(role, stored.as_ref());
            // `taskInGuestScope`.
            matches!((&session, scope), (Some(s), Some(g)) if g.rooms.contains(s))
        })
        .map(|(user, _, _)| user)
        .collect();
    let resource = format!("space:{ws}");
    gw.broadcast(
        &event_message(
            "task.changed",
            json!({ "taskId": task, "workspaceId": ws }),
            None,
        ),
        |ctx| ctx.resources.contains(&resource) && told.contains(&ctx.user_id),
    );
    Ok(())
}

/// `syncNoteLines` while Node owns the space's notes: the ticks this
/// write owed its note lines (`pending_checked`, set by
/// [`super::note_lines::sync`] without a writer) are made by Node as the
/// caller opening each note (`GET /api/notes/{id}` runs `healNoteLines`
/// through Node's live hub). Never fails the write: a tick Node could not
/// make stays owed, as in Node.
pub(super) async fn node_heal(state: &AppState, caller: &Caller, db: &PgPool, task: &str) {
    let notes: Vec<String> = match sqlx::query_scalar(
        "SELECT note_id::text FROM task_note_links
          WHERE task_id = $1::uuid AND anchor IS NOT NULL AND pending_checked IS NOT NULL",
    )
    .bind(task)
    .fetch_all(db)
    .await
    {
        Ok(notes) => notes,
        Err(err) => {
            tracing::warn!(%err, task_id = task, "The owed note lines of a to-do were not read");
            return;
        }
    };
    for note in notes {
        match state
            .upstream
            .call(caller, Method::GET, &format!("/api/notes/{note}"), None)
            .await
        {
            Ok((status, _)) if status.is_success() => {}
            Ok((status, _)) => {
                tracing::warn!(%status, task_id = task, note_id = note, "Node did not open the note: its line tick stays owed");
            }
            Err(err) => {
                tracing::warn!(%err, task_id = task, note_id = note, "Node did not open the note: its line tick stays owed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(guest: Option<Guest>) -> SpaceScope {
        SpaceScope {
            id: "11111111-1111-4111-8111-111111111111".into(),
            role: if guest.is_some() { "guest" } else { "viewer" }.into(),
            archived: false,
            hosts: false,
            guest,
            lines: None,
        }
    }

    #[test]
    fn rows_reach_the_space_or_a_guests_rooms() {
        assert_eq!(
            scope(None).rows("t"),
            "t.workspace_id = $2::uuid AND $1::uuid IS NOT NULL"
        );
        assert_eq!(
            scope(None).lists("l"),
            "l.workspace_id = $2::uuid AND $1::uuid IS NOT NULL"
        );
        let none = scope(Some(Guest {
            rooms: vec![],
            folders: vec![],
        }));
        assert!(none.rows("b").ends_with("AND FALSE"));
        assert!(none.lists("l").ends_with("AND FALSE"));
        let room = "22222222-2222-4222-8222-222222222222";
        let one = scope(Some(Guest {
            rooms: vec![room.into()],
            folders: vec!["a".into()],
        }));
        assert_eq!(
            one.rows("c"),
            format!(
                "c.workspace_id = $2::uuid AND $1::uuid IS NOT NULL AND (c.source_ref ->> 'sessionId') IN ('{room}')"
            )
        );
        assert_eq!(one.folders(), Some(["a".to_owned()].as_slice()));
    }

    #[test]
    fn can_follows_role_and_archive() {
        let viewer = scope(None);
        assert!(viewer.can("read").is_ok());
        assert!(matches!(
            viewer.can("write"),
            Err(Fail::Space("forbidden_role", m)) if m == "Your role (viewer) cannot write in this space"
        ));
        let mut editor = scope(None);
        editor.role = "editor".into();
        assert!(editor.can("write").is_ok());
        editor.archived = true;
        assert!(matches!(
            editor.can("comment"),
            Err(Fail::Space("archived", _))
        ));
        assert!(editor.can("read").is_ok());
    }
}
