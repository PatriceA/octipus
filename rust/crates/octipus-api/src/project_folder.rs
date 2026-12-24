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
    turn_environment,
};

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
    let folder = WorkspaceFs::with_root(&root, &allowed)
        .resolve(path)
        .map_err(|_| {
            Error::Refused(format!(
                "Project folder {path} is outside this workspace's files and the additional workspace paths. Choose a folder inside them, or ask an admin to add its parent to workspace.additionalPaths."
            ))
        })?;
    existing(path, folder).map_err(Error::Refused)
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

/// The folder `session`'s turns work in instead of its workspace files.
/// `None` without a project, in a shared space, and with an execution
/// environment, whose own roots place the project.
///
/// # Errors
/// [`resolve`] refuses the stored folder, or `executionEnvironmentFor` the
/// environment.
pub(crate) async fn of_session(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Option<String>, String> {
    let db = state.db().map_err(|e| e.to_string())?;
    let context = context_of(db, session).await?;
    let Some(path) = named(&context) else {
        return Ok(None);
    };
    if is_shared_workspace(db, ws)
        .await
        .map_err(|e| e.to_string())?
        || Box::pin(turn_environment(state, user, ws, session))
            .await?
            .is_some()
    {
        return Ok(None);
    }
    Ok(Some(Box::pin(resolve(state, user, ws, path)).await?))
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
    Ok(match of_session(state, user, ws, session).await? {
        Some(folder) => WorkspaceFs::at(&folder, &[]),
        None => {
            let files = crate::agent_host::workspace_root(db, root, user, ws).await;
            WorkspaceFs::with_root(&files.to_string_lossy(), &[])
        }
    })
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
/// another folder.
pub(crate) async fn assign(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
    path: &str,
) -> Result<(), String> {
    let db = state.db().map_err(|e| e.to_string())?;
    if is_shared_workspace(db, ws)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err("A shared space does not use a personal project folder.".into());
    }
    let context = context_of(db, session).await?;
    let mut wanted = context.clone();
    wanted["projectPath"] = json!(path);
    let all = configured_environments(state)
        .await
        .map_err(|e| e.to_string())?;
    let folder = match environment_for(&all, user, ws, &wanted)? {
        Some(env) => {
            let folder = environment_cwd(env, Some(path), env["authority"] == "account")?;
            if env["backend"] == "ssh" {
                folder
            } else {
                existing(path, folder)?
            }
        }
        None => resolve(state, user, ws, path).await?,
    };
    if named(&context) == Some(folder.as_str()) {
        return Ok(());
    }
    let busy = || {
        format!(
            "The session is still working in another folder; project folder {path} was not selected."
        )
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
            AND NOT EXISTS (SELECT 1 FROM pipelines WHERE session_id::text = $1
                             AND status IN ('planning', 'running', 'awaiting_approval'))",
    )
    .bind(session)
    .bind(json!({ "devMode": true, "projectPath": folder, "projectName": name }).to_string())
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    if saved.rows_affected() == 0 {
        // The work found may be another run that chose this same folder.
        let now = context_of(db, session).await?;
        if named(&now) != Some(folder.as_str()) {
            return Err(busy());
        }
    }
    Ok(())
}
