//! The project folder of a personal session (`context.projectPath` of a
//! dev-mode session): the one place that decides which folder it may be, for
//! every turn, file view and schedule that works in it.

use std::path::PathBuf;

use octipus_models::js;
use octipus_tools::WorkspaceFs;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::routes::sessions::{
    configured_environments, environment_cwd, environment_for, is_shared_workspace,
};

/// The folders a personal project of `user` in the workspace `ws` may lie in
/// without an execution environment: the workspace files and the configured
/// additional paths.
async fn allowed(state: &AppState, user: &str, ws: Option<&str>) -> Result<WorkspaceFs, Error> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Error::Failed("native route without a database".into()))?;
    let paths = crate::routes::workspace::config_paths(native)
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
    let root = crate::repo_graph::personal_files_root(&native.db, &paths, user, ws)
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
    // An additional path may itself be a link: it allows where it leads.
    let mut allowed = paths.additional;
    let real: Vec<String> = allowed
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    allowed.extend(real);
    Ok(WorkspaceFs::with_root(&root, &allowed))
}

/// `path` as a project folder of `user` in the personal workspace `ws`: an
/// existing folder inside the workspace files or a configured additional
/// path, judged and answered as its canonical path.
///
/// # Errors
/// Why the folder is refused, naming `path`, or what failed.
pub(crate) async fn resolve(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    path: &str,
) -> Result<String, Error> {
    within(&allowed(state, user, ws).await?, path)
}

fn within(files: &WorkspaceFs, path: &str) -> Result<String, Error> {
    let folder = files.resolve(path).map_err(|_| {
        Error::Refused(format!(
            "Project folder {path} is outside this workspace's files and the additional workspace paths. Choose a folder inside them, or ask an admin to add its parent to workspace.additionalPaths."
        ))
    })?;
    existing(path, folder).map_err(Error::Refused)
}

/// The files of a chat in the host or sandbox environment `env`, rooted at
/// its project `path` (else the environment's first folder), judged and
/// answered as its canonical path.
///
/// # Errors
/// The project is outside the environment's folders or is not there.
pub(crate) fn in_environment(env: &Value, path: Option<&str>) -> Result<WorkspaceFs, Error> {
    let roots: Vec<String> = env["roots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let files = WorkspaceFs::in_environment(&roots, path, env["authority"] == "account")
        .map_err(|_| {
            Error::Refused(format!(
                "Project folder {} is outside this environment’s approved folders. Open Settings → Environments & Access.",
                path.unwrap_or_default()
            ))
        })?;
    if let Some(path) = path {
        existing(path, files.root.clone()).map_err(Error::Refused)?;
    }
    Ok(files)
}

/// The project a session's `context` names for an execution environment,
/// which places it without dev mode too.
pub(crate) fn named_in_environment(context: &Value) -> Option<&str> {
    context
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|p| p.starts_with('/'))
}

/// Why [`resolve`] answers no folder.
#[derive(Debug)]
pub(crate) enum Error {
    /// The folder is not one the session may use, or is not there.
    Refused(String),
    /// The check itself failed.
    Failed(String),
}

impl From<Error> for String {
    fn from(e: Error) -> Self {
        match e {
            Error::Refused(m) | Error::Failed(m) => m,
        }
    }
}

fn existing(path: &str, folder: String) -> Result<String, String> {
    match std::fs::metadata(&folder) {
        Ok(m) if m.is_dir() => Ok(folder),
        Ok(_) => Err(format!("Project folder {path} is not a folder.")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "Project folder {path} does not exist. It may have been moved, deleted or unmounted."
        )),
        Err(e) => Err(format!("Project folder {path} cannot be read: {e}")),
    }
}

/// The project a session's `context` names, as stored.
pub(crate) fn named(context: &Value) -> Option<&str> {
    context
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty() && context.get("devMode").is_some_and(js::truthy))
}

async fn context_of(db: &PgPool, session: &str) -> Result<Value, String> {
    let text: Option<Option<String>> =
        sqlx::query_scalar("SELECT context::text FROM sessions WHERE id::text = $1")
            .bind(session)
            .fetch_optional(db)
            .await
            .map_err(|e| e.to_string())?;
    match text.flatten() {
        Some(t) => serde_json::from_str(&t).map_err(|e| e.to_string()),
        None => Ok(json!({})),
    }
}

/// The folder `session`'s turns work in instead of its workspace files, with
/// every folder those turns may use. `None` without a project, in a shared
/// space, and over SSH, where the project is a path on the other machine.
///
/// # Errors
/// The stored folder is refused, or `executionEnvironmentFor` the
/// environment.
pub(crate) async fn placed(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Option<(String, WorkspaceFs)>, String> {
    Ok(placement(state, user, ws, session).await?)
}

async fn placement(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Option<(String, WorkspaceFs)>, Error> {
    let failed = |e: crate::pipeline::Failure| Error::Failed(e.to_string());
    let db = state.db().map_err(failed)?;
    let context = context_of(db, session).await.map_err(Error::Failed)?;
    let in_environment_of = named_in_environment(&context);
    if in_environment_of.is_none() && named(&context).is_none()
        || is_shared_workspace(db, ws).await.map_err(failed)?
    {
        return Ok(None);
    }
    // One reading of the session decides both the environment and the folder.
    let all = configured_environments(state).await.map_err(failed)?;
    if let Some(env) = environment_for(&all, user, ws, &context).map_err(Error::Refused)? {
        return Ok(match in_environment_of {
            Some(path) if env["backend"] != "ssh" => {
                let files = in_environment(env, Some(path))?;
                Some((files.root.clone(), files))
            }
            _ => None,
        });
    }
    let Some(path) = named(&context) else {
        return Ok(None);
    };
    let files = allowed(state, user, ws).await?;
    Ok(Some((within(&files, path)?, files)))
}

/// The checkout `session`'s turns work in: the git checkout around its
/// project folder, as far as its owner's folders reach, else the folder.
///
/// # Errors
/// As [`placed`].
pub(crate) async fn checkout(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Option<String>, Error> {
    let placed = Box::pin(placement(state, user, ws, session)).await?;
    Ok(placed.map(|(folder, files)| enclosing(&folder, &files)))
}

fn enclosing(folder: &str, files: &WorkspaceFs) -> String {
    std::path::Path::new(folder)
        .ancestors()
        .map(|at| at.to_string_lossy())
        .take_while(|at| at != "/" && files.resolve(at).is_ok())
        .find(|at| std::path::Path::new(&**at).join(".git").exists())
        .map_or_else(|| folder.to_owned(), std::borrow::Cow::into_owned)
}

/// The folder of [`placed`].
///
/// # Errors
/// As [`placed`].
pub(crate) async fn of_session(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Option<String>, String> {
    let placed = Box::pin(placed(state, user, ws, session)).await?;
    Ok(placed.map(|(folder, _)| folder))
}

/// Where `session`'s turns start: its project folder, else the files of its
/// workspace under the install root `root`.
///
/// # Errors
/// As [`of_session`].
pub(crate) async fn turn_files(
    state: &AppState,
    db: &PgPool,
    root: &str,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<WorkspaceFs, String> {
    if let Some(folder) = of_session(state, user, ws, session).await? {
        return Ok(WorkspaceFs::at(&folder, &[]));
    }
    let files = crate::agent_host::workspace_root(db, root, user, ws).await;
    Ok(WorkspaceFs::with_root(&files.to_string_lossy(), &[]))
}

/// The folder of [`turn_files`].
///
/// # Errors
/// As [`of_session`].
pub(crate) async fn turn_root(
    state: &AppState,
    db: &PgPool,
    root: &str,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<PathBuf, String> {
    let files = turn_files(state, db, root, user, ws, session).await?;
    Ok(files.root.into())
}

/// Why [`assign`] left the session's folder as it is.
#[derive(Debug, Clone)]
pub(crate) enum NotAssigned {
    /// Work of the session holds its folder; it can be free later.
    Busy(String),
    /// The folder is refused, or the check failed.
    Refused(String),
}

impl NotAssigned {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Busy(m) | Self::Refused(m) => m,
        }
    }
}

impl From<String> for NotAssigned {
    fn from(why: String) -> Self {
        Self::Refused(why)
    }
}

/// Whether two spellings lead to the same existing folder.
fn same_folder(a: &str, b: &str) -> bool {
    std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
}

/// Make `path` the project of `session`, for a schedule that names one. A
/// path an execution environment takes stays inside that environment's
/// folders; any other goes through [`resolve`].
///
/// Call it at the head of the session's turn queue: a queued turn reads the
/// folder when it starts, and no earlier turn is between reading it and
/// having a running agent.
///
/// # Errors
/// The folder or environment is refused, or the session is at work in
/// another folder, which a pipeline that can still be resumed is too.
pub(crate) async fn assign(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
    path: &str,
) -> Result<(), NotAssigned> {
    let db = state.db().map_err(|e| e.to_string())?;
    if is_shared_workspace(db, ws)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err("A shared space does not use a personal project folder."
            .to_owned()
            .into());
    }
    let context = context_of(db, session).await?;
    let mut wanted = context.clone();
    wanted["projectPath"] = json!(path);
    let all = configured_environments(state)
        .await
        .map_err(|e| e.to_string())?;
    let environment = environment_for(&all, user, ws, &wanted)?;
    let folder = match environment {
        Some(env) => {
            let folder = environment_cwd(env, Some(path), env["authority"] == "account")?;
            if env["backend"] != "ssh" {
                in_environment(env, Some(&folder)).map_err(String::from)?;
            }
            folder
        }
        None => resolve(state, user, ws, path).await.map_err(String::from)?,
    };
    let ssh = environment.is_some_and(|env| env["backend"] == "ssh");
    let there = |context: &Value| {
        let now = if environment.is_some() {
            named_in_environment(context)
        } else {
            named(context)
        };
        // A path on another machine has no links to follow here.
        now.is_some_and(|now| now == folder || !ssh && same_folder(now, &folder))
    };
    if there(&context) {
        return Ok(());
    }
    let busy = || {
        NotAssigned::Busy(format!(
            "The session is still working in another folder, or has a pipeline there that can be resumed; project folder {path} was not selected."
        ))
    };
    // An agent's row is written shortly after the agent starts.
    if crate::agent_host::live_manager(state).is_some_and(|m| {
        m.get_by_session(session)
            .iter()
            .any(|a| a.status() == octipus_agent::agent_manager::AgentStatus::Running)
    }) {
        return Err(busy());
    }
    let name = octipus_tools::paths::basename(&folder);
    let saved = sqlx::query(
        "UPDATE sessions SET context = coalesce(context, '{}'::jsonb) || $2::jsonb, updated_at = now()
          WHERE id::text = $1
            AND NOT EXISTS (SELECT 1 FROM agents WHERE session_id::text = $1 AND status = 'running')
            AND NOT EXISTS (SELECT 1 FROM pipelines p WHERE session_id::text = $1
                             AND (status IN ('planning', 'running', 'awaiting_approval', 'paused')
                                  -- Resumes from its checkpoint, in the session's folder.
                                  OR (status IN ('stopped', 'failed')
                                      AND EXISTS (SELECT 1 FROM pipeline_checkpoints c
                                                   WHERE c.pipeline_id = p.id))))",
    )
    .bind(session)
    .bind(json!({ "devMode": true, "projectPath": folder, "projectName": name }).to_string())
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    if saved.rows_affected() == 0 {
        // The work found may be another run that chose this same folder.
        let now = context_of(db, session).await?;
        if !there(&now) {
            return Err(busy());
        }
    }
    Ok(())
}

/// Everything `user` may work in on this machine in the personal workspace
/// `ws`: the workspace files, the additional paths and the folders of the
/// user's execution environments.
async fn own_folders(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
) -> Result<Vec<WorkspaceFs>, String> {
    let mut out = vec![allowed(state, user, ws).await.map_err(String::from)?];
    let all = configured_environments(state)
        .await
        .map_err(|e| e.to_string())?;
    let mine = all.iter().filter(|e| {
        e["userId"] == user
            && (e["workspaceId"].is_null() || e["workspaceId"].as_str() == ws)
            && e["enabled"] == true
            && e["backend"] != "ssh"
    });
    for env in mine {
        out.push(in_environment(env, None)?);
    }
    Ok(out)
}

/// The files among `files`, canonical when they were stored, that `user` may
/// still read in the personal workspace `ws`.
///
/// # Errors
/// The folders cannot be read.
pub(crate) async fn still_allowed(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    files: Vec<String>,
) -> Result<Vec<String>, String> {
    if files.is_empty() {
        return Ok(files);
    }
    let folders = own_folders(state, user, ws).await?;
    let (kept, lost): (Vec<_>, Vec<_>) = files.into_iter().partition(|file| {
        folders
            .iter()
            .any(|f| f.resolve(file).is_ok_and(|real| real == *file))
    });
    if !lost.is_empty() {
        tracing::warn!(
            user,
            files = ?lost,
            "Attachments outside the folders their owner may use now are not available"
        );
    }
    Ok(kept)
}

/// The folders the owner of a pipeline in `session` may have a repository
/// in: those of the session's space, else [`own_folders`].
async fn run_folders(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Vec<WorkspaceFs>, String> {
    let db = state.db().map_err(|e| e.to_string())?;
    if is_shared_workspace(db, ws)
        .await
        .map_err(|e| e.to_string())?
    {
        let member = crate::skill_tools::member(db, user, ws).await;
        let found = crate::routes::sessions::find_any(db, session)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the pipeline's session is gone")?;
        return crate::routes::sessions::files::session_fs(state, &member, &found, &[])
            .await
            .map(|files| vec![files])
            .map_err(|_| "its owner has no access to the files of this space".to_owned());
    }
    own_folders(state, user, ws).await
}

/// What a pipeline does in its repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
    /// Stages work in it: a permission profile may name any folder.
    Stage,
    /// Lanes add work trees to it: the root of a git work tree.
    Lanes,
}

/// `path` as the repository of a pipeline of `user` in `session`, all of it
/// in the folders of [`run_folders`]. Judged when it is set and again
/// whenever a run uses it.
///
/// # Errors
/// Why it is refused, naming `path`.
pub(crate) async fn run_repository(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
    path: &str,
    purpose: Use,
) -> Result<PathBuf, String> {
    use octipus_agent::pipeline_lanes::{NEEDS_REPOSITORY, validate_repository};
    let named = match purpose {
        Use::Stage => "The run's repository".to_owned(),
        Use::Lanes => NEEDS_REPOSITORY.to_owned(),
    };
    let folders = Box::pin(run_folders(state, user, ws, session))
        .await
        .map_err(|why| format!("{named}: {path} cannot be checked: {why}"))?;
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        if purpose == Use::Lanes && !std::path::Path::new(&path).is_absolute() {
            return validate_repository(&path);
        }
        let found = folders
            .iter()
            .find_map(|files| Some((files, files.resolve(&path).ok()?)));
        let Some((files, folder)) = found else {
            return Err(format!(
                "{named}: {path} is outside the folders of this session's owner. Set the run's repoPath to a repository inside them, or ask an admin to add its parent to workspace.additionalPaths."
            ));
        };
        let repo = match purpose {
            Use::Stage => PathBuf::from(existing(&path, folder)?),
            Use::Lanes => validate_repository(&path)?,
        };
        octipus_tools::git::repository::contained(files, &repo.to_string_lossy(), false)
            .map_err(|why| format!("{named}: {why}"))?;
        Ok(repo)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The repository stored for the pipeline `id`, checked by
/// [`run_repository`]; `None` when it has none.
///
/// # Errors
/// As [`run_repository`], or a failed query.
pub(crate) async fn of_pipeline(
    state: &AppState,
    id: &str,
    purpose: Use,
) -> Result<Option<PathBuf>, String> {
    let db = state.db().map_err(|e| e.to_string())?;
    let Some(path) = octipus_agent::pipeline_lanes::run_repository(db, id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let (user, ws, session): (String, Option<String>, String) = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, session_id::text FROM pipelines WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .map_err(|e| e.to_string())?;
    run_repository(state, &user, ws.as_deref(), &session, &path, purpose)
        .await
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkout_is_the_enclosing_one_inside_the_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for made in [".git", "mine/repo/.git", "mine/repo/src/deep", "mine/loose"] {
            std::fs::create_dir_all(root.join(made)).unwrap();
        }
        let at = |p: &str| root.join(p).to_string_lossy().into_owned();
        let files = WorkspaceFs::with_root(&at("mine"), &[]);
        for (folder, wanted) in [
            ("mine/repo/src/deep", "mine/repo"),
            ("mine/repo", "mine/repo"),
            // The one around the folders is not theirs.
            ("mine/loose", "mine/loose"),
        ] {
            assert_eq!(enclosing(&at(folder), &files), at(wanted));
        }
    }
}
