//! What the owner of a personal workspace sets for its work
//! (`GET` and `PUT /api/me/workspaces/{id}/project`): instructions for its
//! conversations, the folders the work is about, and its models
//! ([`crate::workspace_models`]).
//!
//! A conversation keeps the instructions it began with
//! (`session_instructions`), so an edit applies to new ones and the frozen
//! part of a prompt stays as it is.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_agent::prompt::workspace_instructions_block;
use octipus_agent::service::{began_without_instructions, generation_of};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::project_folder::{self, Error};
use crate::routes::sessions::has_scope;
use crate::routes::workspaces::{body, coded};
use crate::workspace_models::{self, Setting};

/// The longest instructions, as a browser counts characters.
const MAX_INSTRUCTIONS: usize = 16_000;
const MAX_REPOS: usize = 50;
const MAX_PATH: usize = 2000;

#[derive(PartialEq)]
struct Repo {
    root: String,
    base: Option<String>,
    default: bool,
}

struct Project {
    instructions: String,
    revision: i32,
    updated_at: Option<String>,
    repos: Vec<Repo>,
    models: Vec<Setting>,
}

/// Whether `ws` is `user`'s own personal workspace.
pub(crate) async fn owned(db: &PgPool, user: &str, ws: &str) -> Result<bool, Failure> {
    if !crate::pipeline::workspace::is_uuid(ws) {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM workspaces
          WHERE id = $1::uuid AND user_id = $2::uuid AND kind = 'personal')",
    )
    .bind(ws)
    .bind(user)
    .fetch_one(db)
    .await?)
}

/// The project of `user`'s own personal workspace `ws`; `None` for any other.
async fn read(db: &PgPool, user: &str, ws: &str) -> Result<Option<Project>, Failure> {
    if !crate::pipeline::workspace::is_uuid(ws) {
        return Ok(None);
    }
    let mut tx = db.begin().await?;
    let found: Option<(Option<String>, Option<i32>, Option<String>)> = sqlx::query_as(
        "SELECT p.instructions, p.revision,
                to_char(p.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
           FROM workspaces w LEFT JOIN workspace_projects p ON p.workspace_id = w.id
          WHERE w.id = $1::uuid AND w.user_id = $2::uuid AND w.kind = 'personal'
            FOR SHARE OF w",
    )
    .bind(ws)
    .bind(user)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((instructions, revision, updated_at)) = found else {
        return Ok(None);
    };
    let repos = repos(&mut *tx, ws).await?;
    let models = workspace_models::read(&mut *tx, ws).await?;
    tx.commit().await?;
    Ok(Some(Project {
        instructions: instructions.unwrap_or_default(),
        revision: revision.unwrap_or(0),
        updated_at,
        repos,
        models,
    }))
}

async fn repos(db: impl sqlx::PgExecutor<'_>, ws: &str) -> Result<Vec<Repo>, sqlx::Error> {
    let rows: Vec<(String, Option<String>, bool)> = sqlx::query_as(
        "SELECT root_path, base_branch, is_default FROM workspace_project_repos
          WHERE workspace_id = $1::uuid ORDER BY position, root_path",
    )
    .bind(ws)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(root, base, default)| Repo {
            root,
            base,
            default,
        })
        .collect())
}

/// The project as the API answers it. Whether a folder or a model can be used
/// is checked now.
async fn answer(state: &AppState, user: &str, ws: &str, p: Project) -> Result<Reply, Failure> {
    let paths = p.repos.iter().map(|r| r.root.clone()).collect();
    let found = project_folder::new_folders(state, user, Some(ws), paths).await;
    let repos: Vec<Value> = p
        .repos
        .iter()
        .zip(found)
        .map(|(r, found)| {
            json!({
                "rootPath": r.root,
                "name": octipus_tools::paths::basename(&r.root),
                "baseBranch": r.base,
                "isDefault": r.default,
                "available": found.is_ok(),
                "reason": found.err().map(String::from),
            })
        })
        .collect();
    Ok(Reply::ok(json!({
        "workspaceId": ws,
        "instructions": p.instructions,
        "revision": p.revision,
        "updatedAt": p.updated_at,
        "repos": repos,
        "models": workspace_models::answer(state.db()?, user, &p.models).await?,
    })))
}

pub(crate) fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Authentication required" }),
    )
}

pub(crate) fn not_found() -> Reply {
    Reply::status(
        StatusCode::NOT_FOUND,
        json!({ "error": "Workspace not found" }),
    )
}

fn conflict() -> Reply {
    coded(
        StatusCode::CONFLICT,
        "These settings were changed since you opened them. Reload them and make your change again.",
        "revision_conflict",
    )
}

fn refused(why: &str, code: &str) -> Reply {
    coded(StatusCode::BAD_REQUEST, why, code)
}

/// `GET /api/me/workspaces/{id}/project`.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    Ok(match read(state.db()?, &user.id, &id).await? {
        Some(project) => answer(&state, &user.id, &id.to_lowercase(), project).await?,
        None => not_found(),
    })
}

struct Change {
    expected: i64,
    instructions: Option<String>,
    repos: Option<Vec<Repo>>,
    models: Option<Vec<Setting>>,
}

impl Change {
    /// Whether everything it asks for is stored already, as after a request
    /// whose answer was lost.
    fn is_stored(&self, p: &Project) -> bool {
        self.instructions
            .as_ref()
            .is_none_or(|text| *text == p.instructions)
            && self.repos.as_ref().is_none_or(|repos| *repos == p.repos)
            && self
                .models
                .as_ref()
                .is_none_or(|models| *models == p.models)
    }
}

/// The request, its types checked as a schema and its rules as sentences.
fn parse(bytes: &Bytes) -> Result<Result<Change, Reply>, Failure> {
    let b = body(bytes)?;
    let invalid = || Failure::Validation("body".into());
    let expected = b
        .get("expectedRevision")
        .and_then(Value::as_f64)
        .filter(|n| n.fract() == 0.0 && (0.0..=f64::from(i32::MAX)).contains(n))
        .ok_or_else(invalid)?;
    #[allow(clippy::cast_possible_truncation)] // a whole number in range
    let expected = expected as i64;
    let instructions = match b.get("instructions") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid()),
    };
    if let Some(text) = &instructions {
        let length = text.encode_utf16().count();
        if length > MAX_INSTRUCTIONS {
            return Ok(Err(refused(
                &format!(
                    "The instructions are too long: {length} characters, and at most {MAX_INSTRUCTIONS} are allowed."
                ),
                "instructions_too_long",
            )));
        }
        if text.contains('\0') {
            return Err(invalid());
        }
    }
    let models = match b.get("models") {
        None => None,
        Some(list) => Some(workspace_models::parse(list).ok_or_else(invalid)?),
    };
    let Some(list) = b.get("repos") else {
        return Ok(Ok(Change {
            expected,
            instructions,
            repos: None,
            models,
        }));
    };
    let list = list.as_array().ok_or_else(invalid)?;
    if list.len() > MAX_REPOS {
        return Ok(Err(refused(
            &format!("A workspace can have at most {MAX_REPOS} repositories."),
            "too_many_repos",
        )));
    }
    let mut repos = Vec::with_capacity(list.len());
    for entry in list {
        let root = entry
            .get("rootPath")
            .and_then(Value::as_str)
            .filter(|p| (1..=MAX_PATH).contains(&p.encode_utf16().count()))
            .ok_or_else(invalid)?;
        let default = match entry.get("isDefault") {
            None => false,
            Some(Value::Bool(d)) => *d,
            Some(_) => return Err(invalid()),
        };
        let base = match entry.get("baseBranch") {
            None | Some(Value::Null) => None,
            Some(name @ Value::String(_)) => {
                match octipus_tools::git::git_ref_name(Some(name), "base branch") {
                    Ok(name) if name.len() <= 255 => Some(name),
                    Ok(_) => {
                        return Ok(Err(refused(
                            "The base branch is too long.",
                            "invalid_branch",
                        )));
                    }
                    Err(e) => return Ok(Err(refused(e.message(), "invalid_branch"))),
                }
            }
            Some(_) => return Err(invalid()),
        };
        repos.push(Repo {
            root: root.to_owned(),
            base,
            default,
        });
    }
    if repos.iter().filter(|r| r.default).count() > 1 {
        return Ok(Err(refused(
            "Only one repository can be the default.",
            "several_defaults",
        )));
    }
    Ok(Ok(Change {
        expected,
        instructions,
        repos: Some(repos),
        models,
    }))
}

/// `repos` with every new path resolved as a project folder. One that is
/// `stored` stays as it is, also while its folder is away.
async fn checked(
    state: &AppState,
    user: &str,
    ws: &str,
    stored: &[Repo],
    mut repos: Vec<Repo>,
) -> Result<Result<Vec<Repo>, Reply>, Failure> {
    let known: HashSet<&str> = stored.iter().map(|r| r.root.as_str()).collect();
    let new: Vec<usize> = (0..repos.len())
        .filter(|i| !known.contains(repos[*i].root.as_str()))
        .collect();
    let paths = new.iter().map(|i| repos[*i].root.clone()).collect();
    let found = project_folder::new_folders(state, user, Some(ws), paths).await;
    for (i, found) in new.into_iter().zip(found) {
        match found {
            // A line of a prompt names it.
            Ok(folder) if folder.chars().any(char::is_control) => {
                return Ok(Err(refused(
                    "A repository's path cannot contain control characters.",
                    "folder_unavailable",
                )));
            }
            Ok(folder) => repos[i].root = folder,
            Err(Error::Refused(why)) => return Ok(Err(refused(&why, "folder_unavailable"))),
            Err(Error::Failed(why)) => return Err(Failure::internal(why)),
        }
    }
    let mut seen = HashSet::new();
    if let Some(twice) = repos.iter().find(|r| !seen.insert(r.root.as_str())) {
        return Ok(Err(refused(
            &format!("The repository {} is listed twice.", twice.root),
            "duplicate_repo",
        )));
    }
    Ok(Ok(repos))
}

/// Replaces the repositories of `ws`, in the owner's order.
async fn write_repos(
    tx: &mut sqlx::PgConnection,
    ws: &str,
    repos: &[Repo],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM workspace_project_repos WHERE workspace_id = $1::uuid")
        .bind(ws)
        .execute(&mut *tx)
        .await?;
    for (position, repo) in (0_i32..).zip(repos) {
        sqlx::query(
            "INSERT INTO workspace_project_repos (workspace_id, root_path, base_branch, is_default, position)
             VALUES ($1::uuid, $2, $3, $4, $5)",
        )
        .bind(ws)
        .bind(&repo.root)
        .bind(&repo.base)
        .bind(repo.default)
        .bind(position)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// `PUT /api/me/workspaces/{id}/project`.
pub(crate) async fn put(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref().map(|u| u.id.as_str()) else {
        return Ok(unauthenticated());
    };
    // It steers every new conversation: more than chatting or reading.
    if !has_scope(&p, "api:write") {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "API token missing required scope \"api:write\"" }),
        ));
    }
    let mut change = match parse(&bytes)? {
        Ok(change) => change,
        Err(reply) => return Ok(reply),
    };
    let db = state.db()?;
    let Some(stored) = read(db, user, &id).await? else {
        return Ok(not_found());
    };
    let ws = id.to_lowercase();
    let outdated = i64::from(stored.revision) != change.expected;
    if let Some(repos) = change.repos.take() {
        change.repos = match checked(&state, user, &ws, &stored.repos, repos).await {
            Ok(Ok(repos)) => Some(repos),
            Ok(Err(_)) | Err(_) if outdated => return Ok(conflict()),
            Ok(Err(reply)) => return Ok(reply),
            Err(failure) => return Err(failure),
        };
    }
    if outdated {
        return Ok(if change.is_stored(&stored) {
            answer(&state, user, &ws, stored).await?
        } else {
            conflict()
        });
    }
    if let Some(models) = &change.models
        && let Some((why, code)) =
            workspace_models::refusal(db, user, &stored.models, models).await?
    {
        return Ok(refused(&why, code));
    }
    let mut tx = db.begin().await?;
    // The workspace may have been deleted, moved or saved since.
    let owned: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid AND kind = 'personal'
            FOR NO KEY UPDATE",
    )
    .bind(&ws)
    .bind(user)
    .fetch_optional(&mut *tx)
    .await?;
    if owned.is_none() {
        return Ok(not_found());
    }
    let saved = sqlx::query(
        "INSERT INTO workspace_projects AS p (workspace_id, instructions)
         SELECT $1::uuid, coalesce($2, '') WHERE $3 = 0
            OR EXISTS (SELECT 1 FROM workspace_projects WHERE workspace_id = $1::uuid)
         ON CONFLICT (workspace_id) DO UPDATE
           SET instructions = coalesce($2, p.instructions), revision = p.revision + 1, updated_at = now()
         WHERE p.revision = $3",
    )
    .bind(&ws)
    .bind(&change.instructions)
    .bind(stored.revision)
    .execute(&mut *tx)
    .await?;
    if saved.rows_affected() == 0 {
        drop(tx);
        // Saved since it was read, perhaps by the same request.
        return Ok(match read(db, user, &ws).await? {
            Some(now) if change.is_stored(&now) => answer(&state, user, &ws, now).await?,
            Some(_) => conflict(),
            None => not_found(),
        });
    }
    if let Some(repos) = &change.repos {
        write_repos(&mut tx, &ws, repos).await?;
    }
    if let Some(models) = &change.models {
        workspace_models::write(&mut tx, &ws, models).await?;
    }
    tx.commit().await?;
    Ok(match read(db, user, &ws).await? {
        Some(project) => answer(&state, user, &ws, project).await?,
        None => not_found(),
    })
}

/// A workspace that gets another owner starts without the old owner's
/// instructions, folders and models: they would steer the new owner's agents
/// and name folders and models that are not theirs.
pub(crate) async fn forget(tx: &mut sqlx::PgConnection, ws: &str) -> Result<(), sqlx::Error> {
    for sql in [
        "DELETE FROM workspace_projects WHERE workspace_id = $1::uuid",
        "DELETE FROM workspace_project_repos WHERE workspace_id = $1::uuid",
        "DELETE FROM workspace_models WHERE workspace_id = $1::uuid",
        "DELETE FROM session_instructions WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = $1::uuid)",
    ] {
        sqlx::query(sql).bind(ws).execute(&mut *tx).await?;
    }
    Ok(())
}

/// The workspace of a session, for work that is only given the session.
///
/// # Errors
/// Database failure.
pub(crate) async fn of_session(db: &PgPool, session: &str) -> Result<Option<String>, sqlx::Error> {
    let found: Option<Option<String>> =
        sqlx::query_scalar("SELECT workspace_id::text FROM sessions WHERE id::text = $1")
            .bind(session)
            .fetch_optional(db)
            .await?;
    Ok(found.flatten())
}

/// The prompt block with the instructions of `session`'s workspace, for every
/// agent that works in the session. Empty without instructions, and for a
/// conversation that is not its owner's alone (a shared space, a room, a
/// group channel).
///
/// The first call of a conversation keeps the text for all later ones; after
/// `/clear` a new conversation begins. The Companion's own conversation never
/// ends, so it always reads the current text.
///
/// # Errors
/// They cannot be read. An agent does not start without them unseen.
pub(crate) async fn instructions(db: &PgPool, session: &str) -> Result<String, String> {
    let read = Box::pin(conversation_instructions(db, session)).await;
    match read {
        Ok(text) => Ok(workspace_instructions_block(&text)),
        Err(e) => Err(format!("The workspace instructions could not be read: {e}")),
    }
}

/// What a session tells about its instructions: its context, the kept
/// generation and text, and the workspace's text now.
type Kept = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

async fn conversation_instructions(db: &PgPool, session: &str) -> Result<String, sqlx::Error> {
    if crate::learning::session_audience(db, session)
        .await?
        .personal_memory_off()
    {
        return Ok(String::new());
    }
    let look = || {
        sqlx::query_as::<_, Kept>(
            "SELECT s.context::text, i.generation, i.instructions, p.instructions
               FROM sessions s
               LEFT JOIN workspaces w ON w.id = s.workspace_id
               LEFT JOIN workspace_projects p ON p.workspace_id = w.id
               LEFT JOIN session_instructions i ON i.session_id = s.id
              WHERE s.id::text = $1
                -- A chat outlives its workspace, with the text it began with.
                AND (s.workspace_id IS NULL OR w.kind = 'personal' AND w.user_id = s.user_id)",
        )
        .bind(session)
    };
    let Some((context, kept, text, now)) = look().fetch_optional(db).await? else {
        return Ok(String::new());
    };
    let context: Value = context
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or(Value::Null);
    let now = now.unwrap_or_default();
    if context
        .get("companionSupervisor")
        .is_some_and(|s| !s.is_null())
    {
        return Ok(now);
    }
    let generation = generation_of(&context);
    if kept.as_deref() == Some(generation.as_str()) {
        return Ok(text.unwrap_or_default());
    }
    // It began before instructions were kept, thus without any.
    let began = began_without_instructions(&context, &generation);
    let first = if began { String::new() } else { now };
    // Of two agents that start at once the first decides.
    let text: Option<String> = sqlx::query_scalar(
        "INSERT INTO session_instructions AS i (session_id, generation, instructions)
         SELECT id, $2, $3 FROM sessions WHERE id::text = $1
         ON CONFLICT (session_id) DO UPDATE SET generation = excluded.generation,
           instructions = CASE WHEN i.generation = excluded.generation THEN i.instructions ELSE excluded.instructions END,
           created_at = CASE WHEN i.generation = excluded.generation THEN i.created_at ELSE now() END
         RETURNING instructions",
    )
    .bind(session)
    .bind(&generation)
    .bind(&first)
    .fetch_optional(db)
    .await?;
    Ok(text.unwrap_or_default())
}

/// The prompt block that tells the Companion the repositories of `ws`; empty
/// without any.
///
/// # Errors
/// They cannot be read.
pub(crate) async fn repositories(db: &PgPool, ws: Option<&str>) -> Result<String, String> {
    use std::fmt::Write as _;
    let Some(ws) = ws else {
        return Ok(String::new());
    };
    let repos = repos(db, ws)
        .await
        .map_err(|e| format!("The workspace repositories could not be read: {e}"))?;
    if repos.is_empty() {
        return Ok(String::new());
    }
    let mut out = "\n\n# Workspace repositories\n\nThe owner chose these folders for the work of this workspace:\n".to_owned();
    for r in &repos {
        let _ = write!(out, "\n- {}", r.root);
        if let Some(base) = &r.base {
            let _ = write!(out, " (base branch {base})");
        }
        if r.default {
            out.push_str(" (default)");
        }
    }
    out.push_str("\n\nPass the path of the repository the work belongs to as `projectPath` when you start a thread or a session. ");
    out.push_str(if repos.iter().any(|r| r.default) {
        "Without `projectPath` it starts in the default repository; `projectPath: null` starts it without a project folder."
    } else {
        "There is no default repository: without `projectPath` it starts without a project folder."
    });
    if repos.len() > 1 {
        out.push_str(" Say in your reply which repository you chose. If the request does not tell which one it means and the choice matters, ask.");
    }
    Ok(out)
}

/// The folder that work of `ws` starts in when its request names none;
/// `None` without a default repository.
///
/// # Errors
/// The default repository cannot be used now, with the reason.
pub(crate) async fn default_folder(
    state: &AppState,
    user: &str,
    ws: &str,
) -> Result<Option<String>, Error> {
    let failed = |e: String| Error::Failed(e);
    let db = state.db().map_err(|e| failed(e.to_string()))?;
    let root: Option<String> = sqlx::query_scalar(
        "SELECT r.root_path FROM workspace_project_repos r JOIN workspaces w ON w.id = r.workspace_id
          WHERE r.workspace_id = $1::uuid AND r.is_default AND w.user_id = $2::uuid AND w.kind = 'personal'",
    )
    .bind(ws)
    .bind(user)
    .fetch_optional(db)
    .await
    .map_err(|e| failed(e.to_string()))?;
    let Some(root) = root else {
        return Ok(None);
    };
    match project_folder::new_folder(state, user, Some(ws), &root).await {
        Ok(folder) => Ok(Some(folder)),
        Err(Error::Refused(why)) => Err(Error::Refused(format!(
            "The default repository of this workspace cannot be used. {why} Choose another default, name a folder, or start without a project folder."
        ))),
        Err(failed) => Err(failed),
    }
}
