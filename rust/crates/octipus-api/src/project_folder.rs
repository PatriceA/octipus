//! The project folder of a personal session (`context.projectPath` of a
//! dev-mode session): the one place that decides which folder it may be, for
//! every turn, file view and schedule that works in it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use octipus_models::js;
use octipus_tools::WorkspaceFs;
use serde_json::{Value, json};
use sqlx::pool::PoolConnection;
use sqlx::{PgConnection, Postgres};

use crate::AppState;
use crate::routes::sessions::{
    configured_environments, environment_cwd, environment_for, is_shared_workspace,
};

/// The folders a personal project of `user` in the workspace `ws` may lie in
/// without an execution environment: the workspace files and the configured
/// additional paths.
async fn allowed(
    state: &AppState,
    db: &mut PgConnection,
    user: &str,
    ws: Option<&str>,
) -> Result<WorkspaceFs, Error> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Error::Failed("native route without a database".into()))?;
    let paths = crate::routes::workspace::config_paths(native)
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
    let root = crate::repo_graph::personal_files_root(db, &paths, user, ws)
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
    let mut db = connection(state).await?;
    within(&allowed(state, &mut db, user, ws).await?, path)
}

/// [`new_folder`] of every one of `paths`, in their order.
pub(crate) async fn new_folders(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    paths: Vec<String>,
) -> Vec<Result<String, Error>> {
    if paths.is_empty() {
        return Vec::new();
    }
    let same = |why: &str| {
        paths
            .iter()
            .map(|_| Err(Error::Failed(why.to_owned())))
            .collect()
    };
    let rule = match Rule::read(state, user, ws).await {
        Ok(rule) => rule,
        Err(e) => return same(&String::from(e)),
    };
    let asked = paths.clone();
    tokio::task::spawn_blocking(move || asked.iter().map(|p| rule.new_folder(p)).collect())
        .await
        .unwrap_or_else(|e| same(&e.to_string()))
}

async fn connection(state: &AppState) -> Result<PoolConnection<Postgres>, Error> {
    let db = state.db().map_err(|e| Error::Failed(e.to_string()))?;
    db.acquire().await.map_err(|e| Error::Failed(e.to_string()))
}

fn within(files: &WorkspaceFs, path: &str) -> Result<String, Error> {
    let folder = files.resolve(path).map_err(|_| {
        Error::Refused(format!(
            "Project folder {path} is outside this workspace's files and the additional workspace paths. Choose a folder inside them, or ask an admin to add its parent to workspace.additionalPaths."
        ))
    })?;
    existing(path, folder)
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
        existing(path, files.root.clone())?;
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

impl Error {
    fn map(self, f: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Refused(m) => Self::Refused(f(m)),
            Self::Failed(m) => Self::Failed(f(m)),
        }
    }
}

impl From<Error> for String {
    fn from(e: Error) -> Self {
        match e {
            Error::Refused(m) | Error::Failed(m) => m,
        }
    }
}

fn existing(path: &str, folder: String) -> Result<String, Error> {
    match std::fs::metadata(&folder) {
        Ok(m) if m.is_dir() => Ok(folder),
        Ok(_) => Err(Error::Refused(format!(
            "Project folder {path} is not a folder."
        ))),
        Err(e) => Err(unread(path, &e)),
    }
}

/// Why the project folder `path` cannot be read. A disk or network folder
/// that does not answer now is no answer about the folder.
fn unread(path: &str, e: &std::io::Error) -> Error {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => Error::Refused(format!(
            "Project folder {path} does not exist. It may have been moved, deleted or unmounted."
        )),
        ErrorKind::PermissionDenied => Error::Refused(format!(
            "Project folder {path} cannot be opened by the server: {e}"
        )),
        _ => Error::Failed(format!("Project folder {path} cannot be read: {e}")),
    }
}

/// The project a session's `context` names, as stored.
pub(crate) fn named(context: &Value) -> Option<&str> {
    context
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty() && context.get("devMode").is_some_and(js::truthy))
}

async fn context_of(db: impl sqlx::PgExecutor<'_>, session: &str) -> Result<Value, String> {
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
    let mut db = connection(state).await?;
    Ok(match placement(state, &mut db, user, ws, session).await? {
        Placement::Here(folder, files) => Some((folder, files)),
        Placement::Remote(_) | Placement::None => None,
    })
}

/// Where a session's own project lies.
enum Placement {
    None,
    /// On this machine, with every folder the session's turns may use.
    Here(String, WorkspaceFs),
    /// On the machine of an SSH environment, as the resource of a claim.
    Remote(String),
}

/// `remote:<environment>:<path>`; the id holds no colon then, so it ends at
/// the first one.
fn remote_resource(environment: &str, folder: &str) -> String {
    let id = environment.replace('%', "%25").replace(':', "%3A");
    format!("remote:{id}:{folder}")
}

/// Every query goes through `db`, which may be in a transaction.
async fn placement(
    state: &AppState,
    db: &mut PgConnection,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Placement, Error> {
    let failed = |e: crate::pipeline::Failure| Error::Failed(e.to_string());
    let context = context_of(&mut *db, session).await.map_err(Error::Failed)?;
    let in_environment_of = named_in_environment(&context);
    if in_environment_of.is_none() && named(&context).is_none()
        || is_shared_workspace(&mut *db, ws).await.map_err(failed)?
    {
        return Ok(Placement::None);
    }
    // One reading of the session decides both the environment and the folder.
    let all = configured_environments(state).await.map_err(failed)?;
    if let Some(env) = environment_for(&all, user, ws, &context).map_err(Error::Refused)? {
        return Ok(match in_environment_of {
            Some(path) if env["backend"] == "ssh" => {
                let folder = environment_cwd(env, Some(path), env["authority"] == "account")
                    .map_err(Error::Refused)?;
                Placement::Remote(remote_resource(
                    env["id"].as_str().unwrap_or_default(),
                    &folder,
                ))
            }
            Some(path) => {
                let files = in_environment(env, Some(path))?;
                Placement::Here(files.root.clone(), files)
            }
            None => Placement::None,
        });
    }
    let Some(path) = named(&context) else {
        return Ok(Placement::None);
    };
    let files = allowed(state, db, user, ws).await?;
    Ok(Placement::Here(within(&files, path)?, files))
}

/// The checkout `session`'s turns work in, as the resource of a claim: on
/// this machine `checkout:<path>`, the git checkout around its project
/// folder as far as its owner's folders reach, else the folder; over SSH
/// `remote:<environment>:<path>`, the folder. Every query goes through `db`,
/// so a claim can ask inside its transaction.
///
/// # Errors
/// As [`placed`].
pub(crate) async fn checkout(
    state: &AppState,
    db: &mut PgConnection,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Option<String>, Error> {
    Ok(match placement(state, db, user, ws, session).await? {
        Placement::Here(folder, files) => Some(format!("checkout:{}", enclosing(&folder, &files))),
        Placement::Remote(resource) => Some(resource),
        Placement::None => None,
    })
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
    db: &sqlx::PgPool,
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

/// The files of `session`'s host or sandbox environment while it names no
/// project: its chat's uploads go to the environment's first folder, not to
/// [`turn_files`]. `None` with a project (those agree), without an
/// environment and over SSH.
///
/// # Errors
/// `executionEnvironmentFor` refuses the environment.
pub(crate) async fn environment_files(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
) -> Result<Option<WorkspaceFs>, String> {
    let selected = crate::routes::sessions::turn_environment(state, user, ws, session).await?;
    match selected {
        Some((env, context))
            if env["backend"] != "ssh" && named_in_environment(&context).is_none() =>
        {
            Ok(Some(in_environment(&env, None)?))
        }
        _ => Ok(None),
    }
}

/// The folder of [`turn_files`].
///
/// # Errors
/// As [`of_session`].
pub(crate) async fn turn_root(
    state: &AppState,
    db: &sqlx::PgPool,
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
    /// The folder is refused.
    Refused(String),
    /// The check itself failed (database, settings, disk), which says nothing
    /// about the folder.
    Failed(String),
}

impl NotAssigned {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Busy(m) | Self::Refused(m) | Self::Failed(m) => m,
        }
    }
}

impl From<String> for NotAssigned {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl From<Error> for NotAssigned {
    fn from(e: Error) -> Self {
        match e {
            Error::Refused(m) => Self::Refused(m),
            Error::Failed(m) => Self::Failed(m),
        }
    }
}

/// Whether two spellings lead to the same existing folder.
fn same_folder(a: &str, b: &str) -> bool {
    std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
}

/// A folder asked for as the project of a session.
struct Wanted {
    folder: String,
    /// Where it leads: the canonical path that was judged, on this machine.
    real: String,
    /// The id of the execution environment it lies in.
    environment: Option<Value>,
    ssh: bool,
}

impl Wanted {
    fn is_project_of(&self, context: &Value) -> bool {
        let now = if self.environment.is_some() {
            named_in_environment(context)
        } else {
            named(context)
        };
        // A path on another machine has no links to follow here.
        now.is_some_and(|now| now == self.folder || !self.ssh && same_folder(now, &self.folder))
    }
}

/// What decides whether `user` may choose a project folder in the personal
/// workspace `ws`, as set now.
struct Rule {
    user: String,
    ws: Option<String>,
    environments: Vec<Value>,
    /// The folders without an execution environment.
    files: WorkspaceFs,
}

impl Rule {
    async fn read(state: &AppState, user: &str, ws: Option<&str>) -> Result<Self, Error> {
        let environments = configured_environments(state)
            .await
            .map_err(|e| Error::Failed(e.to_string()))?;
        let mut db = connection(state).await?;
        Ok(Self {
            user: user.to_owned(),
            ws: ws.map(str::to_owned),
            environments,
            files: allowed(state, &mut db, user, ws).await?,
        })
    }

    /// `path` as the project of a session with `context`, in its execution
    /// environment when it has one. Judged as the turns will find it stored:
    /// a link or a relative path can lead into another environment.
    fn judge(&self, context: &Value, path: &str) -> Result<Wanted, Error> {
        let mut asked = context.clone();
        let mut path = path.to_owned();
        loop {
            asked["projectPath"] = json!(path);
            let environment =
                environment_for(&self.environments, &self.user, self.ws.as_deref(), &asked)
                    .map_err(Error::Refused)?;
            let (folder, real) = if let Some(env) = environment {
                let folder = environment_cwd(env, Some(&path), env["authority"] == "account")
                    .map_err(Error::Refused)?;
                let real = if env["backend"] == "ssh" {
                    folder.clone()
                } else {
                    in_environment(env, Some(&folder))?.root
                };
                (folder, real)
            } else {
                let folder = within(&self.files, &path)?;
                (folder.clone(), folder)
            };
            if folder == path {
                return Ok(Wanted {
                    folder,
                    real,
                    environment: environment.map(|env| env["id"].clone()),
                    ssh: environment.is_some_and(|env| env["backend"] == "ssh"),
                });
            }
            path = folder;
        }
    }

    /// `path` as the project of a new conversation, with its links resolved
    /// unless that leads out of its environment, whose folder may be a link.
    fn new_folder(&self, path: &str) -> Result<String, Error> {
        let none = json!({});
        let wanted = self.judge(&none, path)?;
        if let Ok(same) = self.judge(&none, &wanted.real)
            && same.environment == wanted.environment
        {
            return Ok(same.folder);
        }
        Ok(wanted.folder)
    }
}

/// [`Rule::judge`] with the rule as set now.
async fn wanted(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    context: &Value,
    path: &str,
) -> Result<Wanted, Error> {
    Rule::read(state, user, ws).await?.judge(context, path)
}

/// `path` as the project folder of a new conversation of `user` in the
/// personal workspace `ws`, by the rule its turns follow: in the folders of
/// the execution environment that applies, the default one included, else as
/// [`resolve`]. Asked before anything is stored.
///
/// # Errors
/// Why the folder is refused, naming `path`, or what failed.
pub(crate) async fn new_folder(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    path: &str,
) -> Result<String, Error> {
    Rule::read(state, user, ws).await?.new_folder(path)
}

/// The context of a new conversation that works in `path` ([`new_folder`]).
///
/// # Errors
/// `Refused` when the folder is refused.
pub(crate) async fn for_new(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    path: &str,
) -> Result<Value, NotAssigned> {
    let db = state.db().map_err(|e| e.to_string())?;
    if is_shared_workspace(db, ws)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err(NotAssigned::Refused(NOT_IN_SPACES.into()));
    }
    Ok(context(&new_folder(state, user, ws, path).await?))
}

/// What the context of a new session says about its project `folder`.
pub(crate) fn context(folder: &str) -> Value {
    json!({
        "devMode": true,
        "projectPath": folder,
        "projectName": octipus_tools::paths::basename(folder),
    })
}

/// A chat message to `session` names `path` as its project folder. A
/// conversation that has not begun takes it; one that has must already work
/// there.
///
/// # Errors
/// `Busy` when the conversation has another folder, `Refused` when the folder
/// is refused.
pub(crate) async fn for_message(
    state: &AppState,
    user: &str,
    session: &str,
    path: &str,
) -> Result<(), NotAssigned> {
    let db = state.db().map_err(|e| e.to_string())?;
    let found = sqlx::query_as::<_, (String, Option<String>, String, Option<String>, bool)>(
        "SELECT s.user_id::text, s.workspace_id::text, s.kind, s.context::text,
                EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id)
           FROM sessions s WHERE s.id::text = $1",
    )
    .bind(session)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((owner, ws, kind, context, begun)) = found else {
        return Ok(());
    };
    // The turn refuses these itself.
    if owner != user || kind == "room" {
        return Ok(());
    }
    let ws = ws.as_deref();
    let mut context: Value = match context {
        Some(text) => serde_json::from_str(&text).map_err(|e| e.to_string())?,
        None => json!({}),
    };
    // One message at a time, so a busy session is one with a turn.
    let choosing = choosing(session);
    let _one = choosing.lock().await;
    let now = named_in_environment(&context).or_else(|| named(&context));
    if !begun && now.is_none() {
        let taken = assign_to(state, user, ws, session, path, Some(&context)).await;
        let Err(NotAssigned::Busy(_)) = taken else {
            return taken;
        };
        // It has begun, or another first message was faster, perhaps with the
        // same folder.
        context = context_of(db, session).await?;
    }
    if is_shared_workspace(db, ws)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err(NotAssigned::Refused(NOT_IN_SPACES.into()));
    }
    if wanted(state, user, ws, &context, path)
        .await?
        .is_project_of(&context)
    {
        return Ok(());
    }
    Err(elsewhere(&context, path))
}

/// Held while a first message chooses the folder of `session`.
fn choosing(session: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    Arc::clone(locks.entry(session.to_owned()).or_default())
}

/// Why a conversation with `context` does not work in `path`.
fn elsewhere(context: &Value, path: &str) -> NotAssigned {
    let place = named_in_environment(context)
        .or_else(|| named(context))
        .map_or_else(
            || "without a project folder".to_owned(),
            |now| format!("in {now}"),
        );
    NotAssigned::Busy(format!(
        "This conversation works {place}. Start a new conversation to work in {path}."
    ))
}

pub(crate) const NOT_IN_SPACES: &str = "A shared space does not use a personal project folder.";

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
    assign_to(state, user, ws, session, path, None).await
}

/// [`assign`]; with `unbegun`, the context of a conversation that has not
/// begun, only while it has no message or turn and still that `projectPath`.
/// Of several first messages one finds it so. What was uploaded for that
/// message goes along.
async fn assign_to(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
    path: &str,
    unbegun: Option<&Value>,
) -> Result<(), NotAssigned> {
    let db = state.db().map_err(|e| e.to_string())?;
    if is_shared_workspace(db, ws)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err(NotAssigned::Refused(NOT_IN_SPACES.into()));
    }
    let context = context_of(db, session).await?;
    let mut wanted = self::wanted(state, user, ws, &context, path).await?;
    if wanted.is_project_of(&context) {
        return Ok(());
    }
    let busy = || {
        NotAssigned::Busy(format!(
            "The session is still working in another folder, or has a pipeline there that can be resumed; project folder {path} was not selected."
        ))
    };
    // A turn takes its folder before it stores its message. Held until the
    // folder is stored, so the next turn finds it.
    let _lane = match state.agents.get() {
        Some(host) if unbegun.is_some() => Some(
            host.service
                .turns
                .reserve_idle(
                    session,
                    octipus_agent::service::TurnOptions {
                        private: true,
                        ..octipus_agent::service::TurnOptions::default()
                    },
                )
                .ok_or_else(busy)?,
        ),
        _ => None,
    };
    // An agent's row follows the agent: it is written shortly after the start
    // and still says `running` shortly after the end.
    if let Some(manager) = crate::agent_host::live_manager(state) {
        if manager
            .get_by_session(session)
            .iter()
            .any(|a| a.status() == octipus_agent::agent_manager::AgentStatus::Running)
        {
            return Err(busy());
        }
        if let Some(rows) = manager.persistence() {
            rows.flush().await;
        }
    }
    let mut copied = Vec::new();
    if let Some(before) = unbegun {
        // It may have changed while the lane was taken.
        let now = context_of(db, session).await?;
        if now != context {
            wanted = self::wanted(state, user, ws, &now, path).await?;
            if wanted.is_project_of(&now) {
                return Ok(());
            }
        }
        if now.get("projectPath") != before.get("projectPath") {
            return Err(busy());
        }
        if !wanted.ssh {
            copied = carry_uploads(state, user, ws, session, &wanted.real).await?;
        }
    }
    let saved = save_folder(db, session, &wanted.folder, unbegun).await;
    if matches!(saved, Ok(true)) {
        return Ok(());
    }
    // The work found may be another run that chose this same folder, and an
    // error may have come after the folder was stored.
    let now = context_of(db, session).await?;
    if wanted.is_project_of(&now) {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || remove_copies(&copied))
        .await
        .map_err(|e| e.to_string())?;
    saved?;
    Err(busy())
}

/// Stores `folder` as the project of `session`, unless work holds the one it
/// has; with `unbegun` as [`assign_to`] says. Answers whether it did.
async fn save_folder(
    db: &sqlx::PgPool,
    session: &str,
    folder: &str,
    unbegun: Option<&Value>,
) -> Result<bool, String> {
    sqlx::query(
        "UPDATE sessions SET context = coalesce(context, '{}'::jsonb) || $2::jsonb, updated_at = now()
          WHERE id::text = $1
            AND (NOT $3 OR context->>'projectPath' IS NOT DISTINCT FROM $4
                 AND NOT EXISTS (SELECT 1 FROM messages WHERE session_id::text = $1)
                 AND NOT EXISTS (SELECT 1 FROM session_followups WHERE session_id::text = $1
                                  AND status IN ('pending', 'dispatching', 'interrupted')))
            AND NOT EXISTS (SELECT 1 FROM agents WHERE session_id::text = $1 AND status = 'running')
            AND NOT EXISTS (SELECT 1 FROM pipelines p WHERE session_id::text = $1
                             AND (status IN ('planning', 'running', 'awaiting_approval', 'paused')
                                  -- Resumes from its checkpoint, in the session's folder.
                                  OR (status IN ('stopped', 'failed')
                                      AND EXISTS (SELECT 1 FROM pipeline_checkpoints c
                                                   WHERE c.pipeline_id = p.id))))",
    )
    .bind(session)
    .bind(context(folder).to_string())
    .bind(unbegun.is_some())
    .bind(unbegun.and_then(|c| c.get("projectPath")?.as_str()))
    .execute(db)
    .await
    .map(|saved| saved.rows_affected() > 0)
    .map_err(|e| e.to_string())
}

/// Where chats keep the files attached to them, in the folder they work in.
const ATTACHMENTS: &str = ".octipus/attachments";

/// Where the uploads of `session` go in the folder its turns work in.
pub(crate) fn uploads_of(session: &str) -> String {
    format!("{ATTACHMENTS}/{session}")
}

/// `path` in `fs` itself, not where a link in it would lead.
fn place(fs: &WorkspaceFs, path: &str) -> std::io::Result<PathBuf> {
    let at = std::fs::canonicalize(&fs.root)?.join(path);
    match fs.resolve(path) {
        Ok(real) if std::path::Path::new(&real) == at => Ok(at),
        _ => Err(std::io::Error::other(format!("{path} is a link"))),
    }
}

/// Keeps the attachments in `fs` out of a git repository there, with a
/// `.gitignore` beside them. One that exists stays as it is. Call it before
/// a file is stored.
///
/// # Errors
/// It cannot be written.
pub(crate) fn ignore_attachments(fs: &WorkspaceFs) -> std::io::Result<()> {
    std::fs::create_dir_all(&fs.root)?;
    let dir = match place(fs, ATTACHMENTS) {
        Ok(dir) => dir,
        // `*` there would hide the files of another folder.
        Err(why) => {
            tracing::warn!(%why, "Attachments are stored without a .gitignore");
            return Ok(());
        }
    };
    octipus_models::media::keep_out_of_git(&dir)
}

/// Copy what was uploaded to `session` before it had a project into the
/// canonical `folder`, where the message names it by the same path. Nothing
/// else of the workspace files becomes readable. Answers the copies made;
/// after an error none is left.
async fn carry_uploads(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
    folder: &str,
) -> Result<Vec<PathBuf>, NotAssigned> {
    let from = match environment_files(state, user, ws, session).await? {
        Some(files) => files,
        None => allowed(state, &mut *connection(state).await?, user, ws).await?,
    };
    let to = WorkspaceFs::at(folder, &[]);
    let uploads = uploads_of(session);
    tokio::task::spawn_blocking(move || {
        let mut copied = Vec::new();
        match copy_uploads(&from, &to, &uploads, &mut copied) {
            Ok(()) => Ok(copied),
            Err(e) => {
                remove_copies(&copied);
                Err(e)
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| {
        NotAssigned::Failed(format!(
            "The attached files could not be copied to the project folder: {e}"
        ))
    })
}

fn copy_uploads(
    from: &WorkspaceFs,
    to: &WorkspaceFs,
    uploads: &str,
    copied: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    if std::fs::symlink_metadata(std::path::Path::new(&from.root).join(uploads)).is_err() {
        return Ok(());
    }
    // `<uploads>/<upload>/<name>`, as stored.
    for upload in std::fs::read_dir(place(from, uploads)?)? {
        let upload = upload?;
        if !upload.file_type()?.is_dir() {
            continue;
        }
        let dir = format!("{uploads}/{}", upload.file_name().to_string_lossy());
        for file in std::fs::read_dir(upload.path())? {
            let file = file?;
            let path = format!("{dir}/{}", file.file_name().to_string_lossy());
            let target = place(to, &path)?;
            if !file.file_type()?.is_file() || target.exists() {
                continue;
            }
            ignore_attachments(to)?;
            let new = target.with_file_name(format!(".{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(new.parent().unwrap_or(&new))?;
            // Whichever of the two is there when something fails goes.
            copied.push(new.clone());
            std::fs::copy(file.path(), &new)?;
            std::fs::rename(&new, &target)?;
            copied.pop();
            copied.push(target);
        }
    }
    Ok(())
}

/// Removes the copies `copied`, and the folders of their uploads that are
/// empty then.
fn remove_copies(copied: &[PathBuf]) {
    for file in copied {
        if let Err(why) = std::fs::remove_file(file)
            && why.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(file = %file.display(), %why, "Could not remove the copy of an attachment");
        }
        // `<session>/<upload>`; one that still holds a file stays.
        for dir in file.ancestors().skip(1).take(2) {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// Everything `user` may work in on this machine in the personal workspace
/// `ws`: the workspace files, the additional paths and the folders of the
/// user's execution environments.
async fn own_folders(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
) -> Result<Vec<WorkspaceFs>, Error> {
    let mut db = connection(state).await?;
    let mut out = vec![allowed(state, &mut db, user, ws).await?];
    drop(db);
    let all = configured_environments(state)
        .await
        .map_err(|e| Error::Failed(e.to_string()))?;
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
) -> Result<Vec<WorkspaceFs>, Error> {
    let failed = |e: &dyn std::fmt::Display| Error::Failed(e.to_string());
    let db = state.db().map_err(|e| failed(&e))?;
    if !is_shared_workspace(db, ws).await.map_err(|e| failed(&e))? {
        return own_folders(state, user, ws).await;
    }
    let member = crate::skill_tools::member(db, user, ws)
        .await
        .map_err(|e| failed(&e))?;
    if member.workspace.is_none() {
        return Err(Error::Refused(
            "its owner has no access to the files of this space".to_owned(),
        ));
    }
    let found = crate::routes::sessions::find_any(db, session)
        .await
        .map_err(|e| failed(&e))?
        .ok_or_else(|| Error::Refused("the pipeline's session is gone".to_owned()))?;
    crate::routes::sessions::files::session_fs(state, &member, &found, &[])
        .await
        .map(|files| vec![files])
        .map_err(|why| Error::Failed(why.text()))
}

/// What a pipeline does in its repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
    /// Stages work in the folder; the git tool checks the repository itself.
    Stage,
    /// The server runs git in it: the root of a git work tree, all of which
    /// lies in the owner's folders.
    Lanes,
}

/// `path` as the repository of a pipeline of `user` in `session`, in the
/// folders of [`run_folders`]. Judged when it is set and again whenever a
/// run uses it.
///
/// # Errors
/// Why it is refused, naming `path`, or what failed.
pub(crate) async fn run_repository(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    session: &str,
    path: &str,
    purpose: Use,
) -> Result<PathBuf, Error> {
    use octipus_agent::pipeline_lanes::{NEEDS_REPOSITORY, validate_repository};
    let named = match purpose {
        Use::Stage => "The run's repository",
        Use::Lanes => NEEDS_REPOSITORY,
    };
    let folders = Box::pin(run_folders(state, user, ws, session))
        .await
        .map_err(|e| e.map(|why| format!("{named}: {path} cannot be checked: {why}")))?;
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        if purpose == Use::Lanes && !std::path::Path::new(&path).is_absolute() {
            return validate_repository(&path).map_err(Error::Refused);
        }
        let found: Vec<(&WorkspaceFs, String)> = folders
            .iter()
            .filter_map(|files| Some((files, files.resolve(&path).ok()?)))
            .collect();
        let Some((_, folder)) = found.first() else {
            return Err(Error::Refused(format!(
                "{named}: {path} is outside the folders of this session's owner. Set the run's repoPath to a repository inside them, or ask an admin to add its parent to workspace.additionalPaths."
            )));
        };
        let folder = existing(&path, folder.clone())
            .map_err(|e| e.map(|why| format!("{named}: {why}")))?;
        if purpose == Use::Stage {
            return Ok(folder.into());
        }
        // One answer for no repository and for one that reaches outside, so
        // it does not tell what lies there.
        if !found.iter().any(|(files, _)| contained(files, &folder)) {
            return Err(Error::Refused(format!(
                "{named}: {path} is not a git repository that lies in the folders of this session's owner with all of its parts."
            )));
        }
        validate_repository(&folder).map_err(Error::Refused)
    })
    .await
    .map_err(|e| Error::Failed(e.to_string()))?
}

/// Whether git finds a repository from `folder`, all of it inside `files`.
fn contained(files: &WorkspaceFs, folder: &str) -> bool {
    match octipus_tools::git::repository::contained(files, folder, false) {
        Ok(found) => found.is_some(),
        Err(why) => {
            tracing::info!(folder, "Not a repository the server may use: {why}");
            false
        }
    }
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
) -> Result<Option<PathBuf>, Error> {
    let db = state.db().map_err(|e| Error::Failed(e.to_string()))?;
    let Some(path) = octipus_agent::pipeline_lanes::run_repository(db, id)
        .await
        .map_err(|e| Error::Failed(e.to_string()))?
    else {
        return Ok(None);
    };
    let (user, ws, session) = pipeline_owner(db, id).await?;
    run_repository(state, &user, ws.as_deref(), &session, &path, purpose)
        .await
        .map(Some)
}

/// The user, workspace and session of the pipeline `id`.
async fn pipeline_owner(
    db: &sqlx::PgPool,
    id: &str,
) -> Result<(String, Option<String>, String), Error> {
    sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, session_id::text FROM pipelines WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .map_err(|e| Error::Failed(e.to_string()))
}

/// Whether the server may read the repository git finds from `folder`, where
/// the stages of the pipeline `id` work, for their evidence: all of it lies
/// in the folders of [`run_folders`], or there is none.
///
/// # Errors
/// Why it is refused, or what failed.
pub(crate) async fn evidence_from(state: &AppState, id: &str, folder: &str) -> Result<(), Error> {
    let db = state.db().map_err(|e| Error::Failed(e.to_string()))?;
    let (user, ws, session) = pipeline_owner(db, id).await?;
    let folders = Box::pin(run_folders(state, &user, ws.as_deref(), &session)).await?;
    let folder = folder.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut refused = format!("{folder} is outside the folders of this session's owner");
        for files in folders.iter().filter(|f| f.resolve(&folder).is_ok()) {
            match octipus_tools::git::repository::contained(files, &folder, false) {
                Ok(_) => return Ok(()),
                Err(why) => refused = why,
            }
        }
        Err(Error::Refused(refused))
    })
    .await
    .map_err(|e| Error::Failed(e.to_string()))?
}

#[cfg(test)]
mod tests;
