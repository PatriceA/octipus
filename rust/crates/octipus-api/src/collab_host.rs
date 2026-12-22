//! The live documents of the dark gateway (3j-3b-8e): the `PostgreSQL`
//! [`Host`] of [`octipus_collab::hub::DocumentHub`], Node's `getDocHub()`
//! (src/core/docs/index.ts) over `live-documents.ts`, the space membership
//! and the gateway.
//!
//! One hub per front, created by the gateway's dispatcher when
//! the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `gateway` and `notes`
//! ([`crate::gateway::handlers`]);
//! without it Node's hub owns every live document.
//!
//! Typed ticks reach their tasks on live revision commit. A refresh heals
//! owed ticks and resolves exact ghost links. Space indexing records a
//! catch-up backlog entry when no embedding model is available.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use futures_util::future::BoxFuture;
use octipus_collab::hub::{DocumentHub, Host, Member, Revision, RevisionKind, Role, StoredNote};
use serde_json::Value;
use sqlx::PgPool;

use crate::AppState;
use crate::gateway::Gateway;
use crate::routes::spaces::{self, GuestScope, Refusal, Sp};

/// The hub of this front.
pub type Docs = DocumentHub<PgHost>;

/// `DOC_KEEP_WARM_MS`.
const KEEP_WARM_MS: u64 = 60_000;

/// The database and gateway boundary of the hub.
pub struct PgHost {
    db: PgPool,
    state: Weak<AppState>,
    gateway: Weak<Gateway>,
    /// `membershipVersion`: bumped by [`membership_changed`].
    versions: Mutex<HashMap<(String, String), u64>>,
}

fn refusal(r: Refusal) -> String {
    match r {
        Refusal::Space(code, message) => format!("{code}: {message}"),
        Refusal::Reply(_) => "refused".to_owned(),
        Refusal::Fail(f) => format!("{f:?}"),
    }
}

/// `noteInGuestScope`: the slug is one of the folders (slug form) or lies under one.
pub(crate) fn note_in_guest_scope(slug: &str, folders: &[String]) -> bool {
    let mut seen = HashSet::new();
    folders
        .iter()
        .map(|f| octipus_rag::slugify(f))
        .filter(|f| !f.is_empty() && seen.insert(f.clone()))
        .any(|f| slug == f || slug.starts_with(&format!("{f}/")))
}

impl PgHost {
    #[must_use]
    pub fn new(db: PgPool, state: Weak<AppState>, gateway: Weak<Gateway>) -> Self {
        Self {
            db,
            state,
            gateway,
            versions: Mutex::default(),
        }
    }

    fn bump(&self, workspace: &str, user: &str) {
        *self
            .versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((workspace.to_owned(), user.to_owned()))
            .or_default() += 1;
    }

    async fn member(
        &self,
        user: &str,
        workspace: &str,
        note: &str,
    ) -> Result<Option<Member>, Refusal> {
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| Refusal::Space("unavailable", "front shut down".into()))?;
        let sp = Sp::new(&state).await?;
        let Some(m) = spaces::membership_of(&sp, user, workspace).await? else {
            return Ok(None);
        };
        // A guest reads a note of their folders only (S6).
        if let Some(scope) = &m.scope {
            let slug: Option<(Option<String>, String)> = sqlx::query_as(
                "SELECT workspace_id::text, slug FROM notes WHERE id = $1::uuid LIMIT 1",
            )
            .bind(note)
            .fetch_optional(&self.db)
            .await?;
            let reachable = slug.is_some_and(|(ws, slug)| {
                ws.as_deref() == Some(workspace) && note_in_guest_scope(&slug, &scope.folders)
            });
            if !reachable {
                return Ok(None);
            }
        }
        let Ok(role) = serde_json::from_value::<Role>(Value::String(m.role.clone())) else {
            return Ok(None);
        };
        let mut c = self.db.acquire().await?;
        let name = spaces::display_names(&mut c, &[user.to_owned()])
            .await?
            .into_iter()
            .find(|(id, _)| id == user)
            .map_or_else(|| user.to_owned(), |(_, name)| name);
        let audience = match &m.scope {
            Some(scope) => Some(audience(&mut c, workspace, user, scope).await?),
            None => None,
        };
        Ok(Some(Member {
            role,
            name,
            audience,
        }))
    }
}

async fn audience(
    c: &mut sqlx::PgConnection,
    workspace: &str,
    user: &str,
    scope: &GuestScope,
) -> Result<HashSet<String>, Refusal> {
    Ok(spaces::members_visible_to_guest(c, workspace, user, scope)
        .await?
        .into_iter()
        .collect())
}

impl Host for PgHost {
    fn now(&self) -> u64 {
        u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default()
    }

    fn membership_version(&self, workspace_id: &str, user_id: &str) -> u64 {
        self.versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(workspace_id.to_owned(), user_id.to_owned()))
            .copied()
            .unwrap_or_default()
    }

    /// `loadSpaceNote`.
    fn load<'a>(&'a self, note_id: &'a str) -> BoxFuture<'a, Result<Option<StoredNote>, String>> {
        Box::pin(async move {
            if uuid::Uuid::try_parse(note_id).is_err() {
                return Ok(None);
            }
            let row: Option<(String, String, String, String, bool, bool)> = sqlx::query_as(
                "SELECT n.id::text, n.workspace_id::text, n.body, n.body_sha256,
                    w.archived_at IS NOT NULL, n.archived_at IS NOT NULL
             FROM notes n JOIN workspaces w ON w.id = n.workspace_id
             WHERE n.id = $1::uuid AND w.kind = 'shared' LIMIT 1",
            )
            .bind(note_id)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| e.to_string())?;
            Ok(row.map(
                |(id, workspace_id, body, sha256, space_archived, note_archived)| StoredNote {
                    id,
                    workspace_id,
                    body,
                    sha256,
                    space_archived,
                    note_archived,
                },
            ))
        })
    }

    fn membership<'a>(
        &'a self,
        user_id: &'a str,
        workspace_id: &'a str,
        note_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Member>, String>> {
        Box::pin(async move {
            self.member(user_id, workspace_id, note_id)
                .await
                .map_err(refusal)
        })
    }

    /// `writeBodyIfUnchanged` + `insertRevision`, in one transaction.
    fn persist<'a>(
        &'a self,
        expected_sha: &'a str,
        revision: &'a Revision,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let r = revision;
            if crate::routes::notes_write::carries_template(&Value::String(r.body.clone())) {
                return Err("A note body may not carry a credential template".into());
            }
            let e = |e: sqlx::Error| e.to_string();
            let mut tx = self.db.begin().await.map_err(e)?;
            let before: Option<String> = sqlx::query_scalar(
                "WITH previous AS (
                SELECT id, body FROM notes
                WHERE id = $1::uuid AND workspace_id = $2::uuid AND body_sha256 = $3
                FOR UPDATE
             )
             UPDATE notes n SET body = $4, body_sha256 = $5, updated_at = now()
             FROM previous WHERE n.id = previous.id RETURNING previous.body",
            )
            .bind(&r.note_id)
            .bind(&r.workspace_id)
            .bind(expected_sha)
            .bind(&r.body)
            .bind(&r.sha256)
            .fetch_optional(&mut *tx)
            .await
            .map_err(e)?;
            let Some(before) = before else {
                return Ok(None);
            };
            let mut authors: Vec<&str> = vec![];
            for a in &r.authors {
                if !authors.contains(&a.as_str()) {
                    authors.push(a);
                }
            }
            let origin = serde_json::to_value(r.origin).map_err(|e| e.to_string())?;
            let id: String = sqlx::query_scalar(
                "INSERT INTO note_revisions (note_id, workspace_id, body, body_sha256, authors,
               on_behalf_of_user_id, origin, restored_from)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5::uuid[], $6::uuid, $7, $8::uuid)
             RETURNING id::text",
            )
            .bind(&r.note_id)
            .bind(&r.workspace_id)
            .bind(&r.body)
            .bind(&r.sha256)
            .bind(&authors)
            .bind(&r.on_behalf_of_user_id)
            .bind(origin.as_str())
            .bind(&r.restored_from)
            .fetch_one(&mut *tx)
            .await
            .map_err(e)?;
            tx.commit().await.map_err(e)?;
            // Detached: the hub still holds this note's slot, and a task update
            // writes its line back through the same hub, so awaiting it here
            // deadlocks the save (Node queues reconciliation too).
            if r.origin == RevisionKind::Live
                && before.contains("^todo-")
                && let (Some(state), Some(author)) =
                    (self.state.upgrade(), r.authors.last().cloned())
            {
                let (db, note_id, workspace_id, after) = (
                    self.db.clone(),
                    r.note_id.clone(),
                    r.workspace_id.clone(),
                    r.body.clone(),
                );
                tokio::spawn(async move {
                    use crate::routes::tasks::note_lines::{TaskScope, Who, reconcile};
                    let space = crate::routes::notes_space::Space {
                        ws: workspace_id,
                        user: author.clone(),
                        role: "editor".into(),
                        archived: false,
                        folders: None,
                    };
                    let principal = space.principal();
                    reconcile(
                        Some(&state),
                        &db,
                        TaskScope::Space(&principal),
                        &note_id,
                        (&before, &after),
                        Who {
                            user: &author,
                            on_behalf_of: None,
                        },
                    )
                    .await;
                });
            }
            Ok(Some(id))
        })
    }

    /// `refreshSpaceNote`.
    fn reindex<'a>(
        &'a self,
        note_id: &'a str,
        user_id: &'a str,
        previous_body: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let state = self.state.upgrade();
            crate::routes::notes_write::refresh_space_note(
                state.as_deref(),
                &self.db,
                note_id,
                user_id,
                previous_body,
            )
            .await
            .map_err(|f| format!("{f:?}"))
        })
    }

    fn send(&self, connection_id: &str, message: Value) {
        if let Some(gw) = self.gateway.upgrade() {
            gw.send_to_connection(connection_id, &message);
        }
    }

    fn resource(&self, connection_id: &str, note_id: &str, active: bool) {
        if let Some(gw) = self.gateway.upgrade() {
            let resource = format!("doc:{note_id}");
            gw.with_context(connection_id, |c| {
                if active {
                    c.resources.insert(resource);
                } else {
                    c.resources.remove(&resource);
                }
            });
        }
    }

    /// Space presence hears who opened or left a note.
    fn peers_changed(&self, workspace_id: &str) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let ws = workspace_id.to_owned();
        tokio::spawn(async move {
            let out = match Sp::new(&state).await {
                Ok(sp) => crate::routes::rooms::publish_space_presence(&sp, &ws).await,
                Err(e) => Err(e),
            };
            if out.is_err() {
                tracing::error!(
                    workspace_id = ws,
                    "Telling presence about a document change failed"
                );
            }
        });
    }
}

/// The front's hub, when the gateway is dark.
pub(crate) async fn docs(state: &AppState) -> Option<Arc<Docs>> {
    state.gateway_handler()?.docs().await
}

/// The hub over `db` with the settings' `spaces.*` limits.
pub(crate) fn build(
    db: PgPool,
    state: Weak<AppState>,
    gateway: Weak<Gateway>,
    settings: &crate::pipeline::settings::Settings,
    max_frame_bytes: usize,
) -> Result<Docs, octipus_collab::hub::Error> {
    let n = |key: &str, default: f64| {
        settings
            .service
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or(default)
    };
    // Settings are whole numbers; a negative or fractional one is clamped.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let limits = octipus_collab::hub::Limits {
        note_max_bytes: n("spaces.noteMaxBytes", 114_688.0).max(0.0) as usize,
        updates_per_second: n("spaces.docMaxUpdatesPerSecond", 30.0).max(0.0) as usize,
        persist_debounce_ms: n("spaces.docPersistDebounceMs", 2000.0).max(0.0) as u64,
        reindex_ms: (n("spaces.docReindexMinutes", 10.0) * 60_000.0).max(0.0) as u64,
        base_ttl_ms: (n("spaces.docBaseTtlMinutes", 30.0) * 60_000.0).max(0.0) as u64,
        keep_warm_ms: KEEP_WARM_MS,
    };
    DocumentHub::new(
        Arc::new(PgHost::new(db, state, gateway)),
        limits,
        max_frame_bytes,
    )
}

/// `onMembershipChanged`'s document step: bump the version, then let the
/// hub re-read the member's live documents.
pub(crate) async fn membership_changed(state: &AppState, workspace: &str, user: &str) {
    if let Some(docs) = docs(state).await {
        docs.host().bump(workspace, user);
        if let Err(err) = docs.membership_changed(workspace, user).await {
            tracing::error!(%err, workspace_id = workspace, user_id = user, "Live documents did not follow a membership change");
        }
    }
}

/// `setSpaceArchived`: open documents of the space turn read-only (or back).
pub(crate) async fn space_archived(state: &AppState, workspace: &str, archived: bool) {
    if let Some(docs) = docs(state).await
        && let Err(err) = docs.set_space_archived(workspace, archived).await
    {
        tracing::error!(%err, workspace_id = workspace, archived, "Live documents did not follow a space archive change");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_scope_matches_folder_slugs() {
        let folders = vec!["Projects/Acme".to_owned(), "projects/acme".to_owned()];
        assert!(note_in_guest_scope("projects/acme", &folders));
        assert!(note_in_guest_scope("projects/acme/plan", &folders));
        assert!(!note_in_guest_scope("projects/acme-other", &folders));
        assert!(!note_in_guest_scope("projects", &folders));
        assert!(!note_in_guest_scope("x", &[]));
        assert!(!note_in_guest_scope("x", &["/".to_owned()]));
    }

    #[test]
    fn guest_scope_checks_each_folder_without_widening_prefixes() {
        let folders = vec![
            String::new(),
            "/".to_owned(),
            "Projects/Acme".to_owned(),
            "Other".to_owned(),
        ];
        for slug in [
            "projects/acme",
            "projects/acme/plan",
            "other",
            "other/nested/plan",
        ] {
            assert!(note_in_guest_scope(slug, &folders), "{slug}");
        }
        for slug in [
            "",
            "projects",
            "projects/acme-other",
            "projects/acme2/plan",
            "others",
            "private/other",
        ] {
            assert!(!note_in_guest_scope(slug, &folders), "{slug}");
        }
    }
}
