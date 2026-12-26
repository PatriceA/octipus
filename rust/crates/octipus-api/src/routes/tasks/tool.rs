//! The `tasks` tool group (src/tools/tasks/index.ts) in the personal scope,
//! with the writes of `TaskRepo` it reaches (src/db/repositories/scoped.ts:
//! create, update with its guarded close, checkout, release, comment, the
//! personal layer) and the core/tasks helpers its handlers call (provenance,
//! audit, backlog, next, my-day, smart-lists, rank, repeat, status,
//! structure, timezone).
//!
//! It lives next to the native `/api/tasks` reads so it reuses their SQL,
//! ranking, zone arithmetic ([`super::rank`]), the series spawn of
//! [`crate::reminders`] and the wakeups of [`crate::task_wakeups`], which
//! carry the consistency audit's §2.1 obligations of a close (notification
//! rows, `markRoleHeartbeatDue`, `NOTIFY octipus_task_wakeups`); a close or
//! reopen ticks the note lines of the to-do ([`super::note_lines`]).
//!
//! A turn in a shared space runs in the space's `TaskRepo` scope
//! ([`super::space`]: every member's tasks, a guest's of their rooms,
//! `can()` per role, a member as the only assignee, `afterSpaceTaskWrite`)
//! when the group is built [`Tasks::with_state`]; the role is read fresh
//! from the membership. A group built without the state fails a space turn
//! (a wiring bug: every serving group has it).
//!
//! In a space `todos_from_note` reads and marks the note through this
//! front's live document hub (a suggest-mode space only links it).
//!
//! Not ported (docs/handoffs/770527e1.md): the in-process close listeners
//! (`notifyTaskClosed`), and
//! the in-memory session protection level and flow label
//! (`observeTaskProvenance`; the stored ones are read).
//!
//! The repository writes tell `tasks.changed` on the hub a [`Scope`] holds
//! (`afterWrite` / `changed`); a group built [`Tasks::with_hub`] publishes,
//! one without tells nobody.
//!
//! Deliberate fixes over Node: a database error answers `Task query
//! failed.` instead of Drizzle's `Failed query: …` (known issue #10), and
//! `dueToday` ends the day in the user's zone, not the server's.

use std::collections::{HashMap, HashSet};

use chrono::{Datelike, NaiveDate, NaiveDateTime, Utc};
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::rank::{Zone, next_day, resolve_tz, utc_ms};
use super::{
    ACTIVE, ASSIGNEE_KINDS, FILTERS, IN_WORKSPACE, ROW_JSON, STATUSES, Statuses, list_own,
    next_actions, with_linked_notes,
};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, js_trim};
use crate::reminders::{self, Orphan, Repeat};
use crate::routes::notes::{js_ws, rows};
use crate::routes::notes_write::{self, text};
use crate::task_wakeups::{self, Cause, WakeTask};
use octipus_agent::hub::Hub;
use std::sync::Arc;

use super::note_lines;
use super::space::SpaceScope;
use super::write::changed_event;
use crate::gateway::Gateway;
use octipus_models::js;

const ID: &str = "tasks";
const QUERY_FAILED: &str = "Task query failed.";
const NO_USER: &str =
    "Agent context has no userId: a tool reading user data needs the user it works for";
const IN_SPACE: &str =
    "The tasks tool was built without the app state, so it cannot act in a shared space";
const SPACE_NOTES: &str =
    "todos_from_note in a space needs the live document hub, which this server is not running";
/// `makeTodosFromNote`'s reason when the note takes changes as proposals.
const PROPOSALS: &str = "the note takes changes as proposals here";
/// `TASK_CHECKOUT_TTL_MS` in seconds.
const LEASE_SECONDS: i64 = 1800;
/// `RETRACT_WINDOW_MS`.
const RETRACT_WINDOW_MS: i64 = 600_000;
/// Node's `new Date()` for `updatedAt`: the client clock, in milliseconds.
pub(super) const NOW_MS: &str = "date_trunc('milliseconds', clock_timestamp())";

pub(super) const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List the user's own tasks",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Create, update, or complete the user's tasks",
        default_level: Level::Ask,
        dangerous: false,
    },
];

// ── errors ───────────────────────────────────────────────────────────────

/// A failure inside a handler: Node's thrown message, or a database error
/// (answered as [`QUERY_FAILED`], logged).
#[derive(Debug)]
pub(super) enum Fail {
    Msg(String),
    Db(String),
    /// A `SpaceError` (code, message): its own status through the routes'
    /// error handler ([`super::space`]).
    Space(&'static str, String),
}

impl From<sqlx::Error> for Fail {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e.to_string())
    }
}

impl From<Failure> for Fail {
    fn from(e: Failure) -> Self {
        Self::Db(e.to_string())
    }
}

impl Fail {
    pub(super) fn msg(m: impl Into<String>) -> Self {
        Self::Msg(m.into())
    }

    pub(super) fn message(self) -> String {
        match self {
            Self::Msg(m) | Self::Space(_, m) => m,
            Self::Db(e) => {
                tracing::error!(error = %e, "tasks tool: query failed");
                QUERY_FAILED.to_owned()
            }
        }
    }
}

pub(super) type R<T> = Result<T, Fail>;

// ── the group ────────────────────────────────────────────────────────────

/// The `tasks` group on a database pool. Handlers run on the blocking pool
/// (see `middleware::run_handler`) and block on the runtime there.
pub struct Tasks {
    db: PgPool,
    handlers: Vec<Handler>,
    /// Where `tasks.changed` goes (`publishPersonalTaskChanged`); none: nobody listens.
    hub: Option<Arc<Hub>>,
    /// The front a space turn reads its membership, gateway and note hub from.
    state: Option<Arc<crate::AppState>>,
}

impl Tasks {
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self {
            db,
            handlers: handlers(),
            hub: None,
            state: None,
        }
    }

    /// The group answering space turns too, in the space `RepoScope`.
    #[must_use]
    pub fn with_state(mut self, state: Arc<crate::AppState>) -> Self {
        self.state = Some(state);
        self
    }

    /// `agentPrincipal(context)` in a space as [`SpaceScope`]: the space must
    /// be shared and the user a member of it now (fail closed).
    async fn space_scope(
        &self,
        state: &crate::AppState,
        user: &str,
        space: &str,
    ) -> Result<SpaceScope, ToolError> {
        let failed = |e: &dyn std::fmt::Display| {
            tracing::warn!(error = %e, space, "tasks: space context failed");
            ToolError::Failed(QUERY_FAILED.into())
        };
        let gone = || ToolError::Failed("Space not found".into());
        if !is_uuid(space) || !is_uuid(user) {
            return Err(gone());
        }
        let found: Option<(bool, Option<String>)> = sqlx::query_as(
            "SELECT w.archived_at IS NOT NULL,
                    (SELECT m.role FROM workspace_members m JOIN users u ON u.id = m.user_id
                      WHERE m.workspace_id = w.id AND m.user_id = $2::uuid
                        AND u.is_active = true AND u.kind = 'local' LIMIT 1)
               FROM workspaces w WHERE w.id = $1::uuid AND w.kind = 'shared'",
        )
        .bind(space)
        .bind(user)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| failed(&e))?;
        let Some((archived, Some(role))) = found else {
            return Err(gone());
        };
        let principal = crate::pipeline::Principal {
            user: Some(crate::pipeline::User {
                id: user.to_owned(),
                username: String::new(),
                is_admin: false,
                scopes: Vec::new(),
                credential: crate::pipeline::Credential::ApiToken,
                actor_user_id: None,
            }),
            workspace: Some(crate::pipeline::Workspace::Shared {
                id: space.to_owned(),
                role,
                archived,
            }),
        };
        SpaceScope::of(state, &principal)
            .await
            .map_err(|e| failed(&format!("{e:?}")))?
            .ok_or_else(gone)
    }

    /// The group publishing its writes' `tasks.changed` on `hub`, as Node's
    /// `TaskRepo` does through the gateway.
    #[must_use]
    pub fn with_hub(mut self, hub: Arc<Hub>) -> Self {
        self.hub = Some(hub);
        self
    }
}

fn prop(ty: &str, description: &str) -> Value {
    json!({ "type": ty, "description": description })
}

fn with(mut p: Value, key: &str, v: Value) -> Value {
    p[key] = v;
    p
}

fn schema(props: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let properties: Map<String, Value> = props.into_iter().map(|(k, v)| (k.into(), v)).collect();
    json!({ "type": "object", "properties": properties, "required": required })
}

const REPEAT_DESCRIPTION: &str = "Repeat when completed: daily, weekdays, weekly, monthly, yearly, or \"every N day|week|month|year\"; the next occurrence is created when this one is done";
const SOURCES: [&str; 5] = ["user", "agent", "reader", "research", "email"];

#[allow(clippy::too_many_lines)] // the eight schemas, as Node declares them
fn handlers() -> Vec<Handler> {
    let h = |name, permission_action, description, parameters| Handler {
        name,
        description,
        parameters,
        permission_action,
    };
    let statuses = json!(STATUSES);
    let kinds = json!(ASSIGNEE_KINDS);
    // `default` precedes `enum` in createParameterSchema's output.
    let source = json!({ "type": "string", "description": "Provenance", "default": "agent", "enum": SOURCES });
    let ids = |d| with(prop("array", d), "items", json!({ "type": "string" }));
    vec![
        h(
            "list_tasks",
            "read",
            "List the user's tasks. Optional: status (\"open\"|\"in_progress\"|\"done\"|\"archived\"; default: open and in progress) and dueToday (only tasks due by end of today). Sub-tasks are nested under their parent as `children`; a task that cannot start yet says why in `waiting` (blocked by an open task, or sub-tasks still open). view \"next\" returns active tasks ranked in next-action order (in progress → overdue → due today → high priority → new from email/research → due this week → backlog → waiting), each with a one-line reason. view \"today\" answers \"what is on my plate today\": overdue, due today and My Day (the Today page), what was finished today, and yesterday's unfinished My Day picks (`earlierMyDay`). A task linked to notes lists them in `linkedNotes` (id, title; `line: true` when it was made from a line of that note) — read one with the notes tool.",
            schema(
                vec![
                    (
                        "status",
                        with(
                            prop("string", "Filter by status; \"all\" for every status"),
                            "enum",
                            json!(["open", "in_progress", "done", "archived", "all"]),
                        ),
                    ),
                    (
                        "dueToday",
                        prop("boolean", "Only tasks due by end of today"),
                    ),
                    (
                        "category",
                        prop(
                            "string",
                            "Filter to a category/list (e.g. \"Shopping\"); \"none\" for uncategorized",
                        ),
                    ),
                    (
                        "view",
                        with(
                            prop(
                                "string",
                                "\"next\" = open tasks in next-action order with a reason each; \"today\" = overdue, due today and My Day",
                            ),
                            "enum",
                            json!(["next", "today"]),
                        ),
                    ),
                    (
                        "assigneeKind",
                        with(
                            prop("string", "Only tasks assigned to this kind of assignee"),
                            "enum",
                            kinds.clone(),
                        ),
                    ),
                    (
                        "assigneeRef",
                        prop(
                            "string",
                            "Only tasks assigned to this user / role / node id",
                        ),
                    ),
                    (
                        "limit",
                        prop(
                            "number",
                            "Max tasks to return for view \"next\" (default 10)",
                        ),
                    ),
                ],
                &[],
            ),
        ),
        h(
            "create_task",
            "write",
            "Create a new task for the user. Set source to record where it came from (e.g. \"agent\", \"reader\", \"research\", \"email\"). Set category to file it under a user list (e.g. \"Shopping\", \"House work\"). For a whole plan (phases, sub-tasks, dependencies) use add_tasks instead.",
            schema(
                vec![
                    ("title", prop("string", "Task title")),
                    ("notes", prop("string", "Optional details")),
                    ("priority", prop("number", "Priority 0 (none) to 3 (high)")),
                    (
                        "category",
                        prop(
                            "string",
                            "Optional user category/list, e.g. \"Shopping\" or \"Car\"",
                        ),
                    ),
                    ("dueAt", prop("string", "Due date/time, ISO 8601")),
                    (
                        "remindAt",
                        prop(
                            "string",
                            "Follow-up: when to remind the assignee (ISO 8601; a bare date is the start of that day)",
                        ),
                    ),
                    (
                        "estimate",
                        prop(
                            "string",
                            "Effort estimate in the user's unit, e.g. \"S\", \"M\", \"L\", \"XL\" or \"3h\"",
                        ),
                    ),
                    (
                        "parentId",
                        prop(
                            "string",
                            "Id of the task this is a sub-task of (a phase, an epic)",
                        ),
                    ),
                    (
                        "blockedBy",
                        ids("Ids of tasks that must be done before this one can start"),
                    ),
                    (
                        "important",
                        prop("boolean", "Star it (the user's Important list)"),
                    ),
                    ("repeat", prop("string", REPEAT_DESCRIPTION)),
                    (
                        "myDay",
                        prop("boolean", "Put it in the user's My Day for today"),
                    ),
                    (
                        "assigneeKind",
                        with(
                            prop(
                                "string",
                                "Assign to a user, a role (any agent of it) or a swarm node",
                            ),
                            "enum",
                            kinds.clone(),
                        ),
                    ),
                    (
                        "assigneeRef",
                        prop(
                            "string",
                            "The user / role / node id the task is assigned to (with assigneeKind)",
                        ),
                    ),
                    ("source", source.clone()),
                    (
                        "noteId",
                        prop(
                            "string",
                            "Attach this note to the task (a note id from the notes tool)",
                        ),
                    ),
                ],
                &["title"],
            ),
        ),
        h(
            "add_tasks",
            "write",
            "Add a whole backlog in one call — the way a plan is written, not one create_task per row. Each item is `{ \"title\", \"detail\"?, \"category\"?, \"estimate\"?, \"priority\"?, \"dueAt\"?, \"blockedBy\"?, \"children\"? }`; a plain string is a title. Use `category` for the phase (children inherit it), `children` for sub-tasks, `estimate` for size (\"S\"/\"M\"/\"L\"/\"XL\" or hours), and `blockedBy` for dependencies named by another item's title, its \"#n\" position in the flattened list, or an existing task id. Items are numbered top to bottom, parents before children. A dependency that resolves to nothing fails the whole call and nothing is written.",
            schema(
                vec![
                    (
                        "items",
                        with(
                            prop("array", "Items to add, in plan order"),
                            "items",
                            json!({ "type": "object" }),
                        ),
                    ),
                    ("source", source),
                ],
                &["items"],
            ),
        ),
        h(
            "update_task",
            "write",
            "Update a task's title, notes, status, priority, category, due date, estimate, parent, blockers, assignee, star, repeat or My Day. Set status \"in_progress\" when work on it starts. Completing a repeating task (status \"done\") creates its next occurrence.",
            schema(
                vec![
                    ("id", prop("string", "Task id")),
                    ("title", prop("string", "New title")),
                    ("notes", prop("string", "New notes")),
                    (
                        "status",
                        with(
                            prop("string", "open|in_progress|done|archived"),
                            "enum",
                            statuses,
                        ),
                    ),
                    ("priority", prop("number", "Priority 0..3")),
                    (
                        "category",
                        prop("string", "User category/list; empty string clears it"),
                    ),
                    ("dueAt", prop("string", "Due date/time, ISO 8601")),
                    (
                        "remindAt",
                        prop(
                            "string",
                            "Follow-up date-time, ISO 8601; a new one re-arms the reminder, empty string clears it",
                        ),
                    ),
                    (
                        "estimate",
                        prop("string", "Effort estimate; empty string clears it"),
                    ),
                    (
                        "parentId",
                        prop(
                            "string",
                            "Id of the parent task; empty string makes it top-level",
                        ),
                    ),
                    (
                        "blockedBy",
                        ids(
                            "Ids of tasks that block this one (replaces the list; empty clears it)",
                        ),
                    ),
                    ("important", prop("boolean", "Star or unstar it")),
                    (
                        "repeat",
                        prop(
                            "string",
                            &format!("{REPEAT_DESCRIPTION}; \"none\" stops it"),
                        ),
                    ),
                    (
                        "myDay",
                        prop(
                            "boolean",
                            "true puts it in today's My Day, false takes it out",
                        ),
                    ),
                    (
                        "assigneeKind",
                        with(
                            prop("string", "user|role|node; empty string unassigns"),
                            "enum",
                            json!(["user", "role", "node", ""]),
                        ),
                    ),
                    (
                        "assigneeRef",
                        prop("string", "The user / role / node id (with assigneeKind)"),
                    ),
                ],
                &["id"],
            ),
        ),
        h(
            "complete_task",
            "write",
            "Mark a task as done. A repeating task gets its next occurrence (returned as `next`).",
            schema(vec![("id", prop("string", "Task id"))], &["id"]),
        ),
        h(
            "checkout_task",
            "write",
            "Claim a task before working on it so no other agent picks it up; it moves to in_progress. Fails with the current holder if another agent has it, or with what it waits on if it is blocked. The claim lapses after 30 minutes unless renewed: claiming a task you already hold is fine and renews it, so check out again on long work. complete_task ends the claim; release: true gives it back unfinished (the task returns to open). While another agent holds a task, update_task and complete_task refuse it.",
            schema(
                vec![
                    ("id", prop("string", "Task id")),
                    (
                        "release",
                        prop("boolean", "Give the claim back instead of taking it"),
                    ),
                    (
                        "now",
                        prop(
                            "boolean",
                            "The user asked for this to be done now: claim a future occurrence of a repeating task anyway",
                        ),
                    ),
                ],
                &["id"],
            ),
        ),
        h(
            "add_task_comment",
            "write",
            "Comment on a task — progress, a hand-off note for the next agent, or a question for the user. Comments are kept on the task in order.",
            schema(
                vec![
                    ("id", prop("string", "Task id")),
                    ("body", prop("string", "The comment")),
                ],
                &["id", "body"],
            ),
        ),
        h(
            "todos_from_note",
            "write",
            "Make to-dos from a note: each `- [ ]` line of it that is not a to-do yet becomes one, titled by the line, and the line is marked as linked (ticking either side then ticks the other). Use this, not create_task per line, when asked to make to-dos from a note. Pass `lines` (0-based line numbers) to make only those (a ticked line then becomes a done to-do). Lines already linked are skipped. Where the note takes your changes as proposals (a shared space in suggest mode), the to-dos are made with the note attached and its lines are left unmarked.",
            schema(
                vec![
                    ("noteId", prop("string", "Note id (from the notes tool)")),
                    (
                        "lines",
                        with(
                            prop("array", "Only these 0-based line numbers"),
                            "items",
                            json!({ "type": "number" }),
                        ),
                    ),
                ],
                &["noteId"],
            ),
        ),
    ]
}

impl ToolGroup for Tasks {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.run_async(name, args, ctx))
    }
}

impl Tasks {
    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        // `agentPrincipal` throws first, in every handler.
        if ctx.user_id.is_empty() {
            return Err(ToolError::Failed(NO_USER.into()));
        }
        let space_id = match &ctx.space {
            Some(space) => Some(space.workspace_id.as_str()),
            None if ctx.in_space => Some(ctx.workspace_id.as_deref().unwrap_or_default()),
            None => None,
        };
        let space = match (space_id, &self.state) {
            (None, _) => None,
            (Some(_), None) => return Err(ToolError::Failed(IN_SPACE.into())),
            (Some(id), Some(state)) => Some(self.space_scope(state, &ctx.user_id, id).await?),
        };
        let gateway = self.state.as_ref().and_then(|st| st.gateway());
        let s = Scope {
            db: &self.db,
            user: &ctx.user_id,
            ws: space
                .as_ref()
                .map(|sp| sp.id.as_str())
                .or(ctx.workspace_id.as_deref()),
            admin: false,
            tz: None,
            hub: match &space {
                Some(_) => gateway.map(|g| g.hub().as_ref()),
                None => self.hub.as_deref(),
            },
            space: space.as_ref(),
            gateway: space.as_ref().and(gateway.map(AsRef::as_ref)),
        };
        let thrown = |f: Fail| ToolError::Failed(f.message());
        let caught = |f: Fail| json!({ "error": f.message() });
        match name {
            "list_tasks" => list_tasks(&s, args).await.map_err(thrown),
            "create_task" => Ok(create_task(&s, args, ctx).await.unwrap_or_else(caught)),
            "add_tasks" => Ok(add_tasks(&s, args, ctx).await),
            "update_task" => update_task(&s, args, ctx).await.map_err(thrown),
            "complete_task" => complete_task(&s, args, ctx).await.map_err(thrown),
            "checkout_task" => checkout_task(&s, args, ctx).await.map_err(thrown),
            "add_task_comment" => add_task_comment(&s, args, ctx).await.map_err(thrown),
            "todos_from_note" => {
                // `notesAreProposals` (suggest mode) is read before the call, as Node's.
                let proposals = match s.space {
                    Some(sp) if sp.lines().is_none() => {
                        return Err(ToolError::Failed(SPACE_NOTES.into()));
                    }
                    Some(sp) => notes_are_proposals(&self.db, &sp.id)
                        .await
                        .map_err(thrown)?,
                    None => false,
                };
                todos_from_note(&s, args, ctx, proposals)
                    .await
                    .map_err(thrown)
            }
            other => Err(ToolError::Failed(format!("Unknown tool: {other}"))),
        }
    }
}

// ── the plugin host API's TaskRepo ───────────────────────────────────────

/// `contentRepos(principal).tasks` of a plugin host API call
/// (`routes/plugin_host/tasks.rs`): `principal` personal, or acting in a space.
/// A `SpaceError` is `Ok(Err((code, message)))`; anything else thrown fails.
pub(crate) struct HostTasks {
    db: PgPool,
    user: String,
    ws: String,
    space: Option<SpaceScope>,
    state: Arc<crate::AppState>,
}

pub(crate) type HostOut<T> = Result<Result<T, (&'static str, String)>, Failure>;

fn host_out<T>(r: R<T>) -> HostOut<T> {
    match r {
        Ok(v) => Ok(Ok(v)),
        Err(Fail::Space(code, message)) => Ok(Err((code, message))),
        Err(Fail::Msg(m)) => Err(Failure::internal(m)),
        Err(Fail::Db(e)) => Err(Failure::internal(e)),
    }
}

impl HostTasks {
    /// # Errors
    /// The space context could not be read.
    pub(crate) async fn of(
        state: Arc<crate::AppState>,
        db: PgPool,
        principal: &crate::pipeline::Principal,
    ) -> Result<Self, Failure> {
        let space = SpaceScope::of(&state, principal).await?;
        let (user, ws) = match (&principal.user, &principal.workspace) {
            (
                Some(u),
                Some(
                    crate::pipeline::Workspace::Personal { id }
                    | crate::pipeline::Workspace::Shared { id, .. },
                ),
            ) => (u.id.clone(), id.clone()),
            _ => {
                return Err(Failure::internal(
                    "plugin host: a task call without a principal",
                ));
            }
        };
        Ok(Self {
            db,
            user,
            ws,
            space,
            state,
        })
    }

    fn scope(&self) -> Scope<'_> {
        let gateway = self.state.gateway();
        Scope {
            db: &self.db,
            user: &self.user,
            ws: Some(&self.ws),
            admin: false,
            tz: None,
            hub: gateway.map(|g| g.hub().as_ref()),
            space: self.space.as_ref(),
            gateway: self.space.as_ref().and(gateway.map(AsRef::as_ref)),
        }
    }

    /// `listOwn(status ? { status } : {})`: at most 200 rows, any status unless one is named.
    pub(crate) async fn list_own(&self, status: Option<&str>) -> HostOut<Vec<Value>> {
        let filter = ListFilter {
            status,
            ..ListFilter::default()
        };
        host_out(self.scope().list_raw(&filter, 200).await)
    }

    /// Read one federated task and a bounded thread from the same space row scope.
    pub(crate) async fn federation_read(&self, id: &str) -> HostOut<Option<Value>> {
        let task = match host_out(self.scope().find(id).await)? {
            Ok(Some(task)) => task,
            Ok(None) => return Ok(Ok(None)),
            Err(refusal) => return Ok(Err(refusal)),
        };
        let mut comments: Vec<crate::routes::spaces::Jsonb> = sqlx::query_scalar(
            "SELECT json_build_object('id', c.id, 'taskId', c.task_id, 'userId', c.user_id,
               'authorKind', c.author_kind, 'authorRef', c.author_ref, 'body', c.body,
               'createdAt', to_char(c.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text
             FROM task_comments c WHERE c.task_id = $1::uuid
             ORDER BY c.created_at DESC, c.id DESC LIMIT 201",
        )
        .bind(id)
        .fetch_all(&self.db)
        .await?;
        let truncated = comments.len() > 200;
        comments.truncate(200);
        comments.reverse();
        Ok(Ok(Some(
            json!({"task":task,"comments":comments.into_iter().map(|r| r.0).collect::<Vec<_>>(),
            "truncated":truncated}),
        )))
    }

    /// Create a visitor's task and attribute the audit to that visitor.
    pub(crate) async fn federation_create(&self, data: Map<String, Value>) -> HostOut<Value> {
        let result = self.create(data).await?;
        if let Ok(task) = &result {
            super::write::audit(
                &self.db,
                &self.user,
                task,
                "create",
                &["title", "notes", "priority", "status", "source"],
            )
            .await;
        }
        Ok(result)
    }

    /// `create(data)`: the row, stamped with the caller and workspace.
    pub(crate) async fn create(&self, data: Map<String, Value>) -> HostOut<Value> {
        host_out(self.scope().create(data).await)
    }
}

// ── small JavaScript helpers ─────────────────────────────────────────────

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub(super) fn is_active(status: &str) -> bool {
    ACTIVE.contains(&status)
}

/// `Date.prototype.toISOString`.
fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn ms_of(v: &Value, key: &str) -> Option<i64> {
    str_of(v, key)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis())
}

/// `String(v)` for the JSON values a model sends.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_f64().map_or_else(String::new, js::number_to_string),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `Number(v)`; `None` is `NaN`.
fn js_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => js::string_to_number(s),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        Value::Array(a) => match a.as_slice() {
            [] => Some(0.0),
            [one] => js::string_to_number(&js_string(one)),
            _ => None,
        },
        Value::Object(_) => None,
    }
}

/// `s.slice(0, n)` in UTF-16 units.
pub(super) fn slice16(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n)]
}

/// `new Date(v)` for an ISO 8601 date-time; `None` is an Invalid Date.
// ponytail: RFC 3339, and a zone-less date-time read as UTC (the server
// zone in the containers); JavaScript's parser also takes free forms
// ("Dec 5 2026"). Add them when a model is seen sending one.
fn js_date(v: &str) -> Option<i64> {
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(v) {
        return Some(d.timestamp_millis());
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(v, f).ok())
        .map(|d| d.and_utc().timestamp_millis())
}

/// `Date.UTC(y, m - 1, d)` as a calendar date: out-of-range months and days
/// roll over as JavaScript's do.
fn js_day(y: i32, m: i64, d: i64) -> Option<NaiveDate> {
    let months = i64::from(y) * 12 + m - 1;
    let (year, month) = (
        i32::try_from(months.div_euclid(12)).ok()?,
        u32::try_from(months.rem_euclid(12)).ok()? + 1,
    );
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    first.checked_add_signed(chrono::TimeDelta::try_days(d - 1)?)
}

/// `DATE_ONLY` of rank.ts on a trimmed value: the date `YYYY-MM-DD` names.
fn date_only(value: &str) -> Option<NaiveDate> {
    let t = js_trim(value);
    let b = t.as_bytes();
    let ok = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    if !ok {
        return None;
    }
    let n = |r: std::ops::Range<usize>| t[r].parse::<i64>().ok();
    js_day(i32::try_from(n(0..4)?).ok()?, n(5..7)?, n(8..10)?)
}

// ── scope and rows ───────────────────────────────────────────────────────

/// The personal scope of a call: `$1` the user, `$2` the workspace.
/// `admin`: an admin's by-id reach (`scope()` = `rows(t, { byId: true })`)
/// drops the owner rule of a read or write by id, never the workspace rule;
/// the agent tool is never admin here, the HTTP routes ([`super::write`]) are.
pub(super) struct Scope<'a> {
    pub(super) db: &'a PgPool,
    pub(super) user: &'a str,
    pub(super) ws: Option<&'a str>,
    pub(super) admin: bool,
    /// The zone a request reported (`?tz` / `body.tz`): `resolveUserTimezone`'s
    /// override and `resolveSeriesTimezone`'s requested zone. None for a tool.
    pub(super) tz: Option<&'a str>,
    /// Where the writes' `tasks.changed` go; none: nobody listens.
    pub(super) hub: Option<&'a Hub>,
    /// The space a request acts in ([`super::space`]); none: the personal
    /// scope. In a space `ws` is the space and `admin` is false.
    pub(super) space: Option<&'a SpaceScope>,
    /// The sockets a space's `task.changed` goes to.
    pub(super) gateway: Option<&'a Gateway>,
}

/// `IN_WORKSPACE` on another alias of `tasks`.
fn in_workspace(alias: &str) -> String {
    IN_WORKSPACE.replace("t.workspace_id", &format!("{alias}.workspace_id"))
}

impl Scope<'_> {
    /// `publishPersonalTaskChanged(user, task)`: `tasks.changed { taskId }`
    /// to that user's own connections (`afterWrite` / `changed` of a
    /// personal task).
    pub(super) fn changed(&self, user: &str, task: &str) {
        if let Some(hub) = self.hub {
            hub.publish_event(changed_event(user, task));
        }
    }

    /// [`Self::changed`] for a returned row: its owner hears it; in a space
    /// the space's subscribers (`changed(task)`, a write that cannot change
    /// the assignee).
    pub(super) async fn changed_row(&self, row: &Value) {
        if let Some(space) = self.space {
            let id = str_of(row, "id").unwrap_or_default();
            space.changed(self.db, self.gateway, id, None).await;
        } else if let (Some(user), Some(id)) = (str_of(row, "userId"), str_of(row, "id")) {
            self.changed(user, id);
        }
    }

    /// `changed(row, true)`: a row gone; in a space guests are matched on
    /// its `sourceRef`.
    pub(super) async fn changed_gone(&self, row: &Value) {
        match self.space {
            Some(space) => {
                let id = str_of(row, "id").unwrap_or_default();
                let source = row.get("sourceRef").unwrap_or(&Value::Null);
                space.changed(self.db, self.gateway, id, Some(source)).await;
            }
            None => {
                if let (Some(user), Some(id)) = (str_of(row, "userId"), str_of(row, "id")) {
                    self.changed(user, id);
                }
            }
        }
    }

    /// `afterWrite(task, previous)`: personally its owner hears it; in a
    /// space its subscribers, and a new assignee is notified.
    pub(super) async fn after_write(&self, row: &Value, previous: Option<&Value>) {
        match self.space {
            Some(space) => {
                space
                    .after_write(self.db, self.gateway, (row, previous), self.user)
                    .await;
            }
            None => self.changed_row(row).await,
        }
    }

    /// [`Self::after_write`] of a row known by id only (a series' next
    /// occurrence): in a space read back, as Node has the row.
    async fn after_write_id(&self, owner: &str, id: &str) {
        if self.space.is_none() {
            self.changed(owner, id);
            return;
        }
        match self.find(id).await {
            Ok(Some(row)) => self.after_write(&row, None).await,
            Ok(None) => {}
            Err(err) => {
                tracing::error!(err = %err.message(), task_id = id, "Space task follow-up failed");
            }
        }
    }

    /// `taskScope.can(action)`: the personal scope allows everything.
    pub(super) fn can(&self, action: &str) -> R<()> {
        self.space.map_or(Ok(()), |s| s.can(action))
    }

    /// `rows(t)` on alias `a`, no by-id reach (a list by name): personally
    /// the caller's in the workspace rule; in a space its rows.
    pub(super) fn rows(&self, a: &str) -> String {
        match self.space {
            Some(space) => space.rows(a),
            None => format!("{a}.user_id = $1::uuid AND {}", in_workspace(a)),
        }
    }

    /// `listRows()`: the scope's `task_lists` on alias `t`.
    pub(super) fn list_rows(&self) -> String {
        match self.space {
            Some(space) => space.lists("t"),
            None => format!("t.user_id = $1::uuid AND {IN_WORKSPACE}"),
        }
    }

    /// The rows a by-id read or write reaches on alias `a` (`scope(t)`):
    /// personally the owner (an admin anyone) and the workspace rule; in a
    /// space its rows (`rows(t)`).
    pub(super) fn reach(&self, a: &str) -> String {
        match self.space {
            Some(space) => space.rows(a),
            None => format!(
                "{} AND {}",
                self.by_id_owner().replace("t.", &format!("{a}.")),
                in_workspace(a)
            ),
        }
    }

    /// The owner rule of a by-id read or write on alias `t` (a constant).
    fn by_id_owner(&self) -> &'static str {
        if self.admin {
            "TRUE"
        } else {
            "t.user_id = $1::uuid"
        }
    }

    /// `taskNotWaiting` read through the by-id scope (`this.scope(t)`): an
    /// admin's blockers and children count whoever owns them.
    fn not_waiting(&self) -> String {
        let (b, c) = (self.reach("b"), self.reach("c"));
        format!(
            "NOT EXISTS (SELECT 1 FROM tasks b WHERE b.id = ANY(t.blocked_by) AND b.id <> t.id
            AND b.status IN ('open', 'in_progress') AND {b})
         AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id = t.id AND c.id <> t.id
            AND c.status IN ('open', 'in_progress') AND {c})"
        )
    }

    /// A user's zone (`resolveUserTimezone` without an override).
    async fn zone(&self) -> R<String> {
        Ok(resolve_tz(self.db, self.user, self.tz).await?)
    }

    /// `resolveSeriesTimezone(owner, this.tz)`: a named zone (stored, then
    /// requested) before a fixed offset (stored, then requested), else UTC.
    async fn series_zone(&self, zones: &HashSet<String>, owner: &str) -> R<String> {
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT preferences->>'timezone' FROM users
              WHERE id = $1::uuid AND jsonb_typeof(preferences->'timezone') = 'string'",
        )
        .bind(owner)
        .fetch_optional(self.db)
        .await?
        .flatten();
        let candidates = [stored.as_deref(), self.tz];
        let valid = |z: &&str| reminders::is_valid_tz(zones, z);
        Ok(candidates
            .iter()
            .flatten()
            .find(|z| valid(z) && !super::rank::is_fixed_offset(z))
            .or_else(|| candidates.iter().flatten().find(|z| valid(z)))
            .map_or_else(|| "UTC".to_owned(), |z| (*z).to_owned()))
    }

    /// `findById`: the row when the scope reaches it.
    pub(super) async fn find(&self, id: &str) -> R<Option<Value>> {
        if !is_uuid(id) {
            return Ok(None);
        }
        let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM tasks t WHERE t.id = $3::uuid AND {}",
            self.reach("t")
        )))
        .bind(self.user)
        .bind(self.ws)
        .bind(id)
        .fetch_optional(self.db)
        .await?;
        Ok(text
            .map(|t| rows(&[t]))
            .transpose()?
            .and_then(|mut r| r.pop()))
    }

    /// `ownedIds`: the ids of `ids` the scope reaches.
    async fn owned_ids(&self, ids: &[String]) -> R<HashSet<String>> {
        let valid: Vec<&String> = ids.iter().filter(|i| is_uuid(i)).collect();
        if valid.is_empty() {
            return Ok(HashSet::new());
        }
        let found: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT t.id::text FROM tasks t WHERE t.id = ANY($3::uuid[]) AND {}",
            self.reach("t")
        )))
        .bind(self.user)
        .bind(self.ws)
        .bind(&valid)
        .fetch_all(self.db)
        .await?;
        // As Node: the ids Postgres prints (lower case) are the set.
        Ok(found.into_iter().collect())
    }

    /// `listOwn` as raw rows: `status` one, else `statuses` (none: any), due
    /// by `due_before` (ISO), the category / assignee filters, `limit`.
    async fn list_raw(&self, f: &ListFilter<'_>, limit: i64) -> R<Vec<Value>> {
        let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM tasks t
             WHERE {} AND {FILTERS}
               AND ($8::timestamptz IS NULL OR t.due_at <= $8::timestamptz)
             ORDER BY CASE t.status WHEN 'in_progress' THEN 0 WHEN 'open' THEN 1 WHEN 'done' THEN 2 WHEN 'archived' THEN 3 ELSE 4 END,
               CASE WHEN t.status NOT IN ('open', 'in_progress') THEN coalesce(t.completed_at, t.updated_at) END DESC NULLS LAST,
               t.priority DESC, t.due_at ASC, t.created_at DESC
             LIMIT $9",
            self.rows("t")
        )))
        .bind(self.user)
        .bind(self.ws)
        .bind(f.status)
        .bind(f.statuses)
        .bind(f.category.as_deref())
        .bind(f.assignee_kind)
        .bind(f.assignee_ref)
        .bind(f.due_before.as_deref())
        .bind(limit)
        .fetch_all(self.db)
        .await?;
        Ok(rows(&texts)?)
    }

    /// `withState`: the caller's star, My Day day and own order merged in.
    pub(super) async fn with_state(&self, mut list: Vec<Value>) -> R<Vec<Value>> {
        let ids: Vec<&str> = list.iter().filter_map(|r| str_of(r, "id")).collect();
        let states: Vec<(String, bool, Option<String>, Option<f64>)> = if ids.is_empty() {
            vec![]
        } else {
            sqlx::query_as(
                "SELECT task_id::text, important, my_day_on::text, sort_order FROM task_user_state
                  WHERE user_id = $1::uuid AND task_id = ANY($2::uuid[])",
            )
            .bind(self.user)
            .bind(&ids)
            .fetch_all(self.db)
            .await?
        };
        let by_task: HashMap<&str, _> = states.iter().map(|s| (s.0.as_str(), s)).collect();
        for row in &mut list {
            let st = str_of(row, "id").and_then(|id| by_task.get(id)).copied();
            if let Value::Object(m) = row {
                m.insert("important".into(), Value::Bool(st.is_some_and(|s| s.1)));
                m.insert(
                    "myDayOn".into(),
                    st.and_then(|s| s.2.clone())
                        .map_or(Value::Null, Value::String),
                );
                if let Some(order) = st.and_then(|s| s.3) {
                    m.insert("sortOrder".into(), js::number(order));
                }
            }
        }
        Ok(list)
    }

    /// `setPersonal`: the caller's star and My Day day on a task they reach;
    /// the row as they see it, or `None`. `my_day`: unchanged, cleared, set.
    #[allow(clippy::option_option)]
    pub(super) async fn set_personal(
        &self,
        id: &str,
        important: Option<bool>,
        my_day: Option<Option<&str>>,
        sort: Option<Option<f64>>,
    ) -> R<Option<Value>> {
        let Some(task) = self.find(id).await? else {
            return Ok(None);
        };
        if important.is_some() || my_day.is_some() || sort.is_some() {
            let mut set = vec![format!("updated_at = {NOW_MS}")];
            if important.is_some() {
                set.push("important = EXCLUDED.important".into());
            }
            if my_day.is_some() {
                set.push("my_day_on = EXCLUDED.my_day_on".into());
            }
            if sort.is_some() {
                set.push("sort_order = EXCLUDED.sort_order".into());
            }
            sqlx::query(AssertSqlSafe(format!(
                "INSERT INTO task_user_state (task_id, user_id, important, my_day_on, sort_order)
                 VALUES ($1::uuid, $2::uuid, $3, $4::date, $5)
                 ON CONFLICT (task_id, user_id) DO UPDATE SET {}",
                set.join(", ")
            )))
            .bind(str_of(&task, "id").unwrap_or(id))
            .bind(self.user)
            .bind(important.unwrap_or(false))
            .bind(my_day.flatten())
            .bind(sort.flatten())
            .execute(self.db)
            .await?;
            // Only the caller's view changed: only their connections hear of it.
            self.changed(self.user, str_of(&task, "id").unwrap_or(id));
        }
        Ok(self.with_state(vec![task]).await?.pop())
    }

    /// `linkedNotesOf`: each task's notes the caller reaches, as a summary
    /// names them (`noteRef`), oldest link first.
    async fn linked_notes(&self, ids: &[&str]) -> R<HashMap<String, Vec<Value>>> {
        let mut stubs: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
        with_linked_notes(self.db, self.space, (self.user, self.ws), &mut stubs).await?;
        Ok(stubs
            .into_iter()
            .filter_map(|s| {
                let id = str_of(&s, "id")?.to_owned();
                let notes: Vec<Value> = s["linkedNotes"]
                    .as_array()?
                    .iter()
                    .map(|n| {
                        let mut r = json!({ "id": n["id"], "title": n["title"] });
                        if n["anchor"].as_str().is_some_and(|a| !a.is_empty()) {
                            r["line"] = Value::Bool(true);
                        }
                        if n["archived"] == Value::Bool(true) {
                            r["archived"] = Value::Bool(true);
                        }
                        r
                    })
                    .collect();
                (!notes.is_empty()).then_some((id, notes))
            })
            .collect())
    }

    /// Today's date in the user's zone (`myDayDate`).
    pub(super) async fn my_day_date(&self) -> R<String> {
        let tz = self.zone().await?;
        let zone = Zone {
            db: self.db,
            tz: &tz,
        };
        let wall = zone.walls(&[Utc::now().timestamp_millis()]).await?;
        Ok(wall
            .first()
            .map(|w| w.date.format("%Y-%m-%d").to_string())
            .unwrap_or_default())
    }
}

/// `TaskListFilter` of the tool's list.
#[derive(Default)]
struct ListFilter<'a> {
    status: Option<&'a str>,
    statuses: Option<&'a [&'a str]>,
    category: Option<String>,
    assignee_kind: Option<&'a str>,
    assignee_ref: Option<&'a str>,
    due_before: Option<String>,
}

// ── summaries ────────────────────────────────────────────────────────────

/// `summarize`: the fields a model sees, and `linkedNotes` when any.
fn summarize(t: &Value, notes: Option<&HashMap<String, Vec<Value>>>) -> Value {
    let get = |k: &str| t.get(k).cloned().unwrap_or(Value::Null);
    let mut out = Map::new();
    for k in [
        "id",
        "title",
        "status",
        "priority",
        "category",
        "dueAt",
        "remindAt",
        "completedAt",
        "source",
        "notes",
        "estimate",
        "parentId",
    ] {
        out.insert(k.into(), get(k));
    }
    let blocked = t.get("blockedBy").filter(|b| !b.is_null()).cloned();
    out.insert("blockedBy".into(), blocked.unwrap_or_else(|| json!([])));
    for k in ["assigneeKind", "assigneeRef", "checkedOutBy"] {
        out.insert(k.into(), get(k));
    }
    let important = t.get("important").and_then(Value::as_bool).unwrap_or(false);
    out.insert("important".into(), Value::Bool(important));
    for k in ["repeat", "myDayOn", "repeatNextId"] {
        out.insert(k.into(), get(k));
    }
    let id = str_of(t, "id").unwrap_or_default();
    if let Some(linked) = notes.and_then(|n| n.get(id)) {
        out.insert("linkedNotes".into(), Value::Array(linked.clone()));
    }
    Value::Object(out)
}

/// `WaitingOn`: the active blockers `(id, title)`, in `blockedBy` order,
/// and the number of active children.
pub(super) type Waiting = (Vec<(String, String)>, usize);

/// `waitingOn`: the active blockers (in `blockedBy` order) and the number of
/// active children, against `lookup`.
fn waiting_on(task: &Value, lookup: &[&Value]) -> Waiting {
    let id = str_of(task, "id").unwrap_or_default();
    let by_id: HashMap<&str, &Value> = lookup
        .iter()
        .filter_map(|r| str_of(r, "id").map(|i| (i, *r)))
        .collect();
    let blockers = task
        .get("blockedBy")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|b| *b != id)
        .filter_map(|b| by_id.get(b))
        .filter(|b| str_of(b, "status").is_some_and(is_active))
        .map(|b| {
            (
                str_of(b, "id").unwrap_or_default().to_owned(),
                str_of(b, "title").unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let children = by_id
        .values()
        .filter(|o| {
            str_of(o, "parentId") == Some(id)
                && str_of(o, "id") != Some(id)
                && str_of(o, "status").is_some_and(is_active)
        })
        .count();
    (blockers, children)
}

/// `waitingReason`.
fn waiting_reason((blockers, children): &Waiting) -> Option<String> {
    if let Some((_, first)) = blockers.first() {
        let more = blockers.len() - 1;
        return Some(if more > 0 {
            format!("blocked by \"{first}\" and {more} more")
        } else {
            format!("blocked by \"{first}\"")
        });
    }
    (*children > 0).then(|| {
        format!(
            "{children} sub-task{} open",
            if *children == 1 { "" } else { "s" }
        )
    })
}

/// `nestTasks` then `summarizeTree`: roots in list order, children in the
/// order they were added, each with its `waiting` reason against `lookup`.
fn summarize_tree(
    list: &[Value],
    lookup: &[&Value],
    notes: &HashMap<String, Vec<Value>>,
) -> Vec<Value> {
    fn node(
        t: &Value,
        children: &HashMap<&str, Vec<&Value>>,
        lookup: &[&Value],
        notes: &HashMap<String, Vec<Value>>,
    ) -> Value {
        let mut kids = children
            .get(str_of(t, "id").unwrap_or_default())
            .cloned()
            .unwrap_or_default();
        kids.sort_by_key(|c| ms_of(c, "createdAt").unwrap_or(0));
        let mut out = summarize(t, Some(notes));
        out["waiting"] = waiting_reason(&waiting_on(t, lookup)).map_or(Value::Null, Value::String);
        out["children"] = Value::Array(
            kids.into_iter()
                .map(|c| node(c, children, lookup, notes))
                .collect(),
        );
        out
    }
    let ids: HashSet<&str> = list.iter().filter_map(|t| str_of(t, "id")).collect();
    let mut children: HashMap<&str, Vec<&Value>> = HashMap::new();
    let mut roots = Vec::new();
    for t in list {
        match str_of(t, "parentId").filter(|p| ids.contains(p) && Some(*p) != str_of(t, "id")) {
            Some(p) => children.entry(p).or_default().push(t),
            None => roots.push(t),
        }
    }
    roots
        .into_iter()
        .map(|t| node(t, &children, lookup, notes))
        .collect()
}

// ── value parsing (tool arguments) ───────────────────────────────────────

/// `clampPriority`.
fn clamp_priority(p: Option<&Value>) -> i64 {
    let n = match p {
        Some(Value::Number(n)) => n.as_f64(),
        None | Some(Value::Null) => Some(0.0),
        Some(v) => js::parse_int(&js_string(v)),
    };
    #[allow(clippy::cast_possible_truncation)]
    n.filter(|f| f.is_finite())
        .map_or(0, |f| f.trunc().clamp(0.0, 3.0) as i64)
}

/// `normalizeSource`.
fn normalize_source(s: Option<&Value>) -> &'static str {
    s.and_then(Value::as_str)
        .and_then(|s| SOURCES.iter().find(|x| **x == s).copied())
        .unwrap_or("agent")
}

/// `normalizeCategory`: trimmed, empty → null, 100 units.
pub(super) fn normalize_category(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_str).map(js_trim) {
        Some(c) if !c.is_empty() => Value::String(slice16(c, 100).to_owned()),
        _ => Value::Null,
    }
}

/// `normalizeEstimate`: trimmed, empty → null, 40 units.
pub(super) fn normalize_estimate(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_str).map(js_trim) {
        Some(e) if !e.is_empty() => Value::String(slice16(e, 40).to_owned()),
        _ => Value::Null,
    }
}

/// `idOrNull`.
fn id_or_null(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_str).map(js_trim) {
        Some(id) if !id.is_empty() => Value::String(id.to_owned()),
        _ => Value::Null,
    }
}

/// `idList`: strings only, trimmed, non-empty, first of each kept.
pub(super) fn id_list(v: Option<&Value>) -> Vec<String> {
    let raw: Vec<&Value> = match v {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(s @ Value::String(_)) => vec![s],
        _ => vec![],
    };
    let mut out: Vec<String> = Vec::new();
    for id in raw.into_iter().filter_map(Value::as_str).map(js_trim) {
        if !id.is_empty() && !out.iter().any(|o| o == id) {
            out.push(id.to_owned());
        }
    }
    out
}

/// `repeatArg`: what `normalizeRepeat` reads.
fn repeat_arg(v: Option<&Value>) -> Value {
    let Some(Value::String(s)) = v else {
        return v.cloned().unwrap_or(Value::Null);
    };
    let text = js_trim(s).to_lowercase();
    if matches!(text.as_str(), "" | "none" | "never") {
        return Value::Null;
    }
    let every = text
        .strip_prefix("every")
        .filter(|r| r.starts_with(js_ws))
        .map(|r| r.trim_start_matches(js_ws));
    if let Some(rest) = every {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let unit = rest[digits..].trim_start_matches(js_ws);
        let unit = unit.strip_suffix('s').unwrap_or(unit);
        let spaced = rest[digits..].starts_with(js_ws);
        if (1..=3).contains(&digits)
            && spaced
            && ["day", "week", "month", "year"].contains(&unit)
            && let Ok(n) = rest[..digits].parse::<u32>()
        {
            return json!({ "unit": unit, "interval": n });
        }
    }
    Value::String(text)
}

/// `assigneePatch`: absent both → no keys; else the pair, or a clear.
pub(super) fn assignee_patch(
    kind: Option<&Value>,
    r: Option<&Value>,
    patch: &mut Map<String, Value>,
) -> R<()> {
    if kind.is_none() && r.is_none() {
        return Ok(());
    }
    let empty =
        |v: Option<&Value>| matches!(v, Some(Value::Null)) || v.and_then(Value::as_str) == Some("");
    if empty(kind) || (kind.is_none() && empty(r)) {
        patch.insert("assigneeKind".into(), Value::Null);
        patch.insert("assigneeRef".into(), Value::Null);
        return Ok(());
    }
    let Some(kind) = kind else {
        return Err(Fail::msg("assigneeKind is required with assigneeRef"));
    };
    let Some(k) = kind.as_str().filter(|k| ASSIGNEE_KINDS.contains(k)) else {
        return Err(Fail::msg(format!(
            "Invalid assigneeKind \"{}\" — expected user | role | node",
            js_string(kind)
        )));
    };
    let reference = r
        .and_then(Value::as_str)
        .map_or("", |s| slice16(js_trim(s), 200));
    if reference.is_empty() {
        return Err(Fail::msg("assigneeRef is required with assigneeKind"));
    }
    patch.insert("assigneeKind".into(), json!(k));
    patch.insert("assigneeRef".into(), json!(reference));
    Ok(())
}

impl Scope<'_> {
    /// `dateOnlyToEndOfDay` / `dateOnlyToStartOfDay` in the user's zone.
    async fn day_edge(&self, day: NaiveDate, end: bool) -> R<i64> {
        let tz = self.zone().await?;
        let zone = Zone {
            db: self.db,
            tz: &tz,
        };
        let midnight = utc_ms(if end { next_day(day) } else { day }, 0, 0);
        let at = zone.instants(&[midnight]).await?;
        Ok(at.first().copied().unwrap_or(midnight) - i64::from(end))
    }

    /// `parseDueAt`: null on absent or garbage; a bare date ends that day.
    async fn parse_due_at(&self, v: Option<&Value>) -> R<Value> {
        let Some(s) = v.and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Ok(Value::Null);
        };
        if let Some(day) = date_only(s) {
            return Ok(json!(iso(self.day_edge(day, true).await?)));
        }
        Ok(js_date(s).map_or(Value::Null, |ms| json!(iso(ms))))
    }

    /// `parseRemindAt`: absent or empty → null; garbage is an error.
    async fn parse_remind_at(&self, v: Option<&Value>) -> R<Value> {
        let s = match v {
            None | Some(Value::Null) => return Ok(Value::Null),
            Some(Value::String(s)) if s.is_empty() => return Ok(Value::Null),
            Some(Value::String(s)) => s,
            Some(_) => return Err(Fail::msg("remindAt must be an ISO 8601 date-time")),
        };
        if let Some(day) = date_only(s) {
            return Ok(json!(iso(self.day_edge(day, false).await?)));
        }
        js_date(s).map(|ms| json!(iso(ms))).ok_or_else(|| {
            Fail::msg(format!(
                "Invalid remindAt \"{s}\" — expected an ISO 8601 date"
            ))
        })
    }

    /// `parseTaskDate(value, field, user, tz)` (and the route's `parseDueAt`):
    /// a bare date is the end (`dueAt`) or start (`remindAt`) of that day in
    /// the user's zone; anything else ISO 8601; garbage is an error.
    pub(super) async fn task_date(&self, value: &str, field: &str) -> R<Value> {
        if let Some(day) = date_only(value) {
            return Ok(json!(iso(self.day_edge(day, field == "dueAt").await?)));
        }
        js_date(value).map(|ms| json!(iso(ms))).ok_or_else(|| {
            Fail::msg(format!(
                "Invalid {field} \"{value}\" — expected an ISO 8601 date"
            ))
        })
    }

    /// `normalizeRepeat(v)` as JSON (null: no rule); a bad rule is an error.
    pub(super) async fn repeat_rule(&self, v: &Value) -> R<Value> {
        let zones = reminders::zones(self.db).await?;
        reminders::normalize_repeat(v, zones)
            .map(|r| r.map_or(Value::Null, |r| r.to_json()))
            .map_err(Fail::Msg)
    }

    /// `normalizeRepeat(repeatArg(v))` as JSON (null: no rule).
    async fn repeat_of(&self, v: Option<&Value>) -> R<Value> {
        let zones = reminders::zones(self.db).await?;
        reminders::normalize_repeat(&repeat_arg(v), zones)
            .map(|r| r.map_or(Value::Null, |r| r.to_json()))
            .map_err(Fail::Msg)
    }

    /// `stampSeries(rule, dueAt, resolveSeriesTimezone(owner))`.
    async fn stamp_series(&self, rule: &Value, due: Option<&str>, owner: &str) -> R<Value> {
        let zones = reminders::zones(self.db).await?;
        // ponytail: a stored rule is re-normalised (Node spreads it as is);
        // equal for every rule these paths store.
        let Ok(Some(mut rule)): Result<Option<Repeat>, _> =
            reminders::normalize_repeat(rule, zones)
        else {
            return Ok(rule.clone());
        };
        let fallback = self.series_zone(zones, owner).await?;
        let zone = rule
            .tz
            .clone()
            .filter(|z| reminders::is_valid_tz(zones, z))
            .unwrap_or(fallback);
        rule.tz = Some(zone.clone());
        let old = rule.anchor_day.take();
        if matches!(rule.unit, "month" | "year") {
            let at = due
                .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
                .map_or_else(|| Utc::now().timestamp_millis(), |d| d.timestamp_millis());
            let w = reminders::wall_clock(self.db, at, &zone).await?;
            let dim = reminders::days_in_month(w.date.year(), w.date.month());
            let keep = old.is_some_and(|o| o.min(dim) == w.date.day());
            rule.anchor_day = Some(if keep { old.unwrap_or(1) } else { w.date.day() });
        }
        Ok(rule.to_json())
    }
}

// ── the repository writes ────────────────────────────────────────────────

/// SQL of a patch key: `(column, value expression over v.p, the jsonb patch)`.
fn column(key: &str) -> Option<(&'static str, &'static str)> {
    Some(match key {
        "title" => ("title", "v.p->>'title'"),
        "notes" => ("notes", "v.p->>'notes'"),
        "status" => ("status", "v.p->>'status'"),
        "priority" => ("priority", "(v.p->>'priority')::integer"),
        "category" => ("category", "v.p->>'category'"),
        "dueAt" => ("due_at", "(v.p->>'dueAt')::timestamptz"),
        "remindAt" => ("remind_at", "(v.p->>'remindAt')::timestamptz"),
        "remindedAt" => ("reminded_at", "(v.p->>'remindedAt')::timestamptz"),
        "completedAt" => ("completed_at", "(v.p->>'completedAt')::timestamptz"),
        "estimate" => ("estimate", "v.p->>'estimate'"),
        "parentId" => ("parent_id", "(v.p->>'parentId')::uuid"),
        "blockedBy" => (
            "blocked_by",
            "ARRAY(SELECT jsonb_array_elements_text(v.p->'blockedBy'))::uuid[]",
        ),
        "repeat" => ("repeat", "NULLIF(v.p->'repeat', 'null'::jsonb)"),
        "assigneeKind" => ("assignee_kind", "v.p->>'assigneeKind'"),
        "assigneeRef" => ("assignee_ref", "v.p->>'assigneeRef'"),
        "source" => ("source", "v.p->>'source'"),
        "sourceRef" => ("source_ref", "NULLIF(v.p->'sourceRef', 'null'::jsonb)"),
        "checkedOutBy" => ("checked_out_by", "v.p->>'checkedOutBy'"),
        "checkedOutAt" => ("checked_out_at", "(v.p->>'checkedOutAt')::timestamptz"),
        "checkoutRunId" => ("checkout_run_id", "v.p->>'checkoutRunId'"),
        _ => return None,
    })
}

/// `tasks` columns in schema order, with the `data` key each takes.
const INSERT_COLUMNS: [(&str, &str); 27] = [
    ("id", ""),
    ("user_id", "userId"),
    ("workspace_id", "workspaceId"),
    ("title", "title"),
    ("notes", "notes"),
    ("status", "status"),
    ("priority", "priority"),
    ("category", "category"),
    ("parent_id", "parentId"),
    ("blocked_by", "blockedBy"),
    ("estimate", "estimate"),
    ("assignee_kind", "assigneeKind"),
    ("assignee_ref", "assigneeRef"),
    ("checked_out_by", "checkedOutBy"),
    ("checked_out_at", "checkedOutAt"),
    ("checkout_run_id", "checkoutRunId"),
    ("due_at", "dueAt"),
    ("remind_at", "remindAt"),
    ("reminded_at", "remindedAt"),
    ("completed_at", "completedAt"),
    ("sort_order", ""),
    ("repeat", "repeat"),
    ("repeat_next_id", ""),
    ("source", "source"),
    ("source_ref", "sourceRef"),
    ("created_at", ""),
    ("updated_at", ""),
];

/// Drizzle's `DrizzleQueryError` text for `TaskRepo.create`'s insert, which
/// Node's route answers as its 400 (a NUL in a text field, for one).
/// ponytail: a date param prints as its ISO string, Node's as `String(Date)`;
/// exact when no date is set, which is the NUL case the baseline records.
fn drizzle_insert(user: &str, ws: Option<&str>, data: &Map<String, Value>) -> String {
    let param = |v: &Value| match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => format!(
            "{{{}}}",
            a.iter()
                .map(|e| format!(
                    "\"{}\"",
                    js_string(e).replace('\\', "\\\\").replace('"', "\\\"")
                ))
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(_) => v.to_string(),
        other => other.to_string(),
    };
    let (mut values, mut params) = (Vec::new(), Vec::new());
    for (_, key) in INSERT_COLUMNS {
        let value = match key {
            "userId" => Some(Value::from(user)),
            "workspaceId" => Some(ws.map_or(Value::Null, Value::from)),
            "" => None,
            k => data.get(k).cloned(),
        };
        match value {
            Some(v) => {
                params.push(param(&v));
                values.push(format!("${}", params.len()));
            }
            None => values.push("default".into()),
        }
    }
    let cols = INSERT_COLUMNS
        .iter()
        .map(|(c, _)| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Failed query: insert into \"tasks\" ({cols}) values ({}) returning {cols}\nparams: {}",
        values.join(", "),
        params.join(",")
    )
}

/// `taskLeaseFree(actor)` with the actor as `$n`.
fn lease_free(n: u8) -> String {
    format!(
        "(t.checked_out_by IS NULL OR t.checked_out_by = ${n} OR t.checked_out_at < now() - interval '{LEASE_SECONDS} seconds')"
    )
}

/// `taskOccurrenceStarted`.
const OCCURRENCE_STARTED: &str = "(t.repeat IS NULL OR t.due_at IS NULL OR
    (t.due_at AT TIME ZONE (CASE WHEN t.repeat->>'tz' ~ '^[A-Za-z][A-Za-z0-9_/+-]*$' THEN t.repeat->>'tz' ELSE 'UTC' END))::date
    <= (now() AT TIME ZONE (CASE WHEN t.repeat->>'tz' ~ '^[A-Za-z][A-Za-z0-9_/+-]*$' THEN t.repeat->>'tz' ELSE 'UTC' END))::date)";

impl Scope<'_> {
    /// `checkStructure`: parent and blockers reachable, no self-reference,
    /// no cycle through the parent chain.
    async fn check_structure(&self, patch: &Map<String, Value>, self_id: Option<&str>) -> R<()> {
        let parent = patch.get("parentId").and_then(Value::as_str);
        let blocked: Vec<String> = patch
            .get("blockedBy")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if parent.is_some() && parent == self_id {
            return Err(Fail::msg("A task cannot be its own parent"));
        }
        if self_id.is_some_and(|s| blocked.iter().any(|b| b == s)) {
            return Err(Fail::msg("A task cannot block itself"));
        }
        let mut wanted: Vec<String> = parent.map(str::to_owned).into_iter().collect();
        wanted.extend(blocked.iter().cloned());
        if wanted.is_empty() {
            return Ok(());
        }
        let owned = self.owned_ids(&wanted).await?;
        if parent.is_some_and(|p| !owned.contains(p)) {
            return Err(Fail::msg("Parent task not found"));
        }
        if let Some(missing) = blocked.iter().find(|b| !owned.contains(*b)) {
            return Err(Fail::msg(format!("Blocking task not found: {missing}")));
        }
        if let (Some(parent), Some(me)) = (parent, self_id) {
            let mut cursor = Some(parent.to_owned());
            let mut depth = 0;
            while let Some(c) = cursor {
                if c == me || depth >= 50 {
                    return Err(Fail::msg(
                        "That parent would make the task its own ancestor",
                    ));
                }
                cursor = self
                    .find(&c)
                    .await?
                    .and_then(|r| str_of(&r, "parentId").map(str::to_owned));
                depth += 1;
            }
        }
        Ok(())
    }

    /// `checkAssignee` in the personal scope.
    fn check_assignee(kind: Option<&str>, reference: Option<&str>, owner: &str) -> R<()> {
        if kind == Some("user") && reference != Some(owner) {
            return Err(Fail::msg(
                "A personal task can be assigned only to its owner",
            ));
        }
        Ok(())
    }

    /// `checkAssignee`: the personal rule, or the space's ([`super::space`]).
    async fn assignee_ok(&self, kind: Option<&str>, reference: Option<&str>, owner: &str) -> R<()> {
        match self.space {
            Some(space) => space.check_assignee(self.db, kind, reference).await,
            None => Self::check_assignee(kind, reference, owner),
        }
    }

    /// `stampRow` → `writeWorkspace` → `assertPersonalWorkspace`; in a
    /// space, always the space.
    async fn write_workspace(&self) -> R<()> {
        if self.space.is_some() {
            return Ok(());
        }
        let Some(ws) = self.ws else { return Ok(()) };
        if !is_uuid(ws) {
            return Err(Fail::msg(format!("Not a workspace id: {ws}")));
        }
        let kind: Option<String> =
            sqlx::query_scalar("SELECT kind FROM workspaces WHERE id = $1::uuid")
                .bind(ws)
                .fetch_optional(self.db)
                .await?;
        if kind.as_deref() == Some("shared") {
            return Err(Fail::msg(
                "Personal repositories cannot write into a shared workspace; use contentRepos(principal) with the space principal",
            ));
        }
        Ok(())
    }

    /// `TaskRepo.create`: the row, stamped with the caller and workspace.
    pub(super) async fn create(&self, mut data: Map<String, Value>) -> R<Value> {
        self.can("write")?;
        self.check_structure(&data, None).await?;
        self.write_workspace().await?;
        if let Some(rule) = data.get("repeat").filter(|r| !r.is_null()).cloned() {
            let due = data.get("dueAt").and_then(Value::as_str).map(str::to_owned);
            let stamped = self.stamp_series(&rule, due.as_deref(), self.user).await?;
            data.insert("repeat".into(), stamped);
        }
        self.assignee_ok(
            data.get("assigneeKind").and_then(Value::as_str),
            data.get("assigneeRef").and_then(Value::as_str),
            self.user,
        )
        .await?;
        let (cols, exprs): (Vec<&str>, Vec<&str>) = data.keys().filter_map(|k| column(k)).unzip();
        let sep = if cols.is_empty() { "" } else { ", " };
        let text: Result<String, _> = sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO tasks AS t (user_id, workspace_id{sep}{})
             SELECT $1::uuid, $2::uuid{sep}{} FROM (SELECT $3::jsonb AS p) v
             RETURNING {ROW_JSON}",
            cols.join(", "),
            exprs.join(", ")
        )))
        .bind(self.user)
        .bind(self.ws)
        .bind(Value::Object(data.clone()).to_string())
        .fetch_one(self.db)
        .await;
        let text = match text {
            Err(sqlx::Error::Database(_)) if self.space.is_none() => {
                return Err(Fail::Msg(drizzle_insert(self.user, self.ws, &data)));
            }
            other => other?,
        };
        let row = rows(&[text])?
            .pop()
            .ok_or_else(|| Fail::Db("insert returned no row".into()))?;
        self.after_write(&row, None).await;
        Ok(row)
    }

    /// One `UPDATE … RETURNING` of `updateRow`, with the pre-update status.
    async fn update_once(
        &self,
        id: &str,
        sets: &str,
        values: &Value,
        actor: Option<&str>,
        extra: &str,
    ) -> R<Option<(Value, String)>> {
        let holder = if actor.is_some() {
            format!(" AND {}", lease_free(5))
        } else {
            String::new()
        };
        let row: Option<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
            "UPDATE tasks t SET {sets}, updated_at = {NOW_MS} FROM (SELECT $3::jsonb AS p) v
              WHERE t.id = $4::uuid AND {}{holder}{extra}
             RETURNING {ROW_JSON}, (SELECT pre.status FROM tasks pre WHERE pre.id = t.id)",
            self.reach("t")
        )))
        .bind(self.user)
        .bind(self.ws)
        .bind(values.to_string())
        .bind(id)
        .bind(actor)
        .fetch_optional(self.db)
        .await?;
        let Some((text, previous)) = row else {
            return Ok(None);
        };
        Ok(rows(&[text])?.pop().map(|r| (r, previous)))
    }

    /// `updateRow`: the write and, when it closed the task, the active
    /// status it left.
    async fn update_row(
        &self,
        id: &str,
        mut safe: Map<String, Value>,
        actor: Option<&str>,
    ) -> R<Option<(Value, Option<String>)>> {
        if safe.contains_key("parentId") || safe.contains_key("blockedBy") {
            self.check_structure(&safe, Some(id)).await?;
        }
        if safe.contains_key("assigneeKind") || safe.contains_key("assigneeRef") {
            let Some(current) = self.find(id).await? else {
                return Ok(None);
            };
            let pick = |k: &str| {
                safe.get(k)
                    .map_or_else(|| str_of(&current, k), Value::as_str)
            };
            self.assignee_ok(
                pick("assigneeKind"),
                pick("assigneeRef"),
                str_of(&current, "userId").unwrap_or_default(),
            )
            .await?;
        }
        let status = safe
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if status
            .as_deref()
            .is_some_and(|s| s == "open" || !is_active(s))
        {
            for k in ["checkedOutBy", "checkedOutAt", "checkoutRunId"] {
                safe.insert(k.into(), Value::Null);
            }
        }
        if safe.contains_key("remindAt") && !safe.contains_key("remindedAt") {
            let Some(current) = self.find(id).await? else {
                return Ok(None);
            };
            let at = |v: Option<&Value>| {
                v.and_then(Value::as_str)
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|d| d.timestamp_millis())
            };
            if at(current.get("remindAt")) != at(safe.get("remindAt")) {
                safe.insert("remindedAt".into(), Value::Null);
            }
        }
        let sets: Vec<String> = safe
            .keys()
            .filter_map(|k| column(k))
            .map(|(c, e)| format!("{c} = {e}"))
            .collect();
        let sets = if sets.is_empty() {
            "title = t.title".to_owned()
        } else {
            sets.join(", ")
        };
        let values = Value::Object(safe);
        let is_close = status
            .as_deref()
            .is_some_and(|s| STATUSES.contains(&s) && !is_active(s));
        if !is_close {
            return Ok(self
                .update_once(id, &sets, &values, actor, "")
                .await?
                .map(|(r, _)| (r, None)));
        }
        let active = " AND t.status IN ('open', 'in_progress')";
        if let Some((row, prev)) = self.update_once(id, &sets, &values, actor, active).await? {
            return Ok(Some((row, Some(prev).filter(|p| is_active(p)))));
        }
        let closed = " AND t.status NOT IN ('open', 'in_progress')";
        if let Some((row, _)) = self.update_once(id, &sets, &values, actor, closed).await? {
            return Ok(Some((row, None)));
        }
        Ok(self
            .update_once(id, &sets, &values, actor, "")
            .await?
            .map(|(row, prev)| (row, Some(prev).filter(|p| is_active(p)))))
    }

    /// `TaskRepo.update`, with what follows a write: the series, the
    /// wakeups and the note lines.
    pub(super) async fn update(
        &self,
        id: &str,
        mut patch: Map<String, Value>,
        actor: Option<&str>,
    ) -> R<Option<Value>> {
        if !is_uuid(id) {
            return Ok(None);
        }
        self.can("write")?;
        let new_status = patch
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reopening = new_status.as_deref().is_some_and(is_active);
        let touches_series = patch.contains_key("repeat") || patch.contains_key("dueAt");
        // In a space the row before the write tells whether the assignee changed.
        let previous = if self.space.is_some() || reopening || touches_series {
            self.find(id).await?
        } else {
            None
        };
        if let (Some(prev), true) = (&previous, touches_series) {
            let rule = patch
                .get("repeat")
                .or_else(|| prev.get("repeat"))
                .filter(|r| !r.is_null())
                .cloned();
            if let Some(rule) = rule {
                let due = patch
                    .get("dueAt")
                    .or_else(|| prev.get("dueAt"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let owner = str_of(prev, "userId").unwrap_or(self.user).to_owned();
                let stamped = self.stamp_series(&rule, due.as_deref(), &owner).await?;
                patch.insert("repeat".into(), stamped);
            }
        }
        let Some((mut row, closed_from)) = self.update_row(id, patch, actor).await? else {
            return Ok(None);
        };
        let was_active = previous
            .as_ref()
            .and_then(|p| str_of(p, "status"))
            .is_some_and(is_active);
        if let Some(from) = &closed_from {
            if row.get("repeat").is_some_and(|r| !r.is_null())
                && row.get("repeatNextId").is_none_or(Value::is_null)
            {
                row = self.next_of_series(row).await;
            }
            self.wake_after(&row, from, Cause::Closed).await;
        } else if reopening
            && let Some(prev) = previous.as_ref().filter(|_| !was_active)
            && let Some(next) = str_of(prev, "repeatNextId")
            && let Some(source) = self.retract_next(id, next).await?
        {
            let gone = json!({ "id": next, "userId": row["userId"], "sourceRef": source });
            self.changed_gone(&gone).await;
            row["repeatNextId"] = Value::Null;
        }
        self.after_write(&row, previous.as_ref()).await;
        let row_active = str_of(&row, "status").is_some_and(is_active);
        let ticked = if closed_from.is_some() && str_of(&row, "status") == Some("done") {
            Some(true)
        } else if reopening && previous.is_some() && !was_active && row_active {
            Some(false)
        } else {
            None
        };
        if let Some(checked) = ticked {
            let lines = match self.space {
                Some(space) => super::note_lines::Lines::Space(space.lines()),
                None => super::note_lines::Lines::Personal,
            };
            super::note_lines::sync(self.db, &row, checked, lines).await;
        }
        Ok(Some(row))
    }

    /// `nextOfSeries` with `claim`: the finished row as it now is; a failure
    /// is logged (the cron sweep makes the occurrence later).
    async fn next_of_series(&self, finished: Value) -> Value {
        let made = async {
            let zones = reminders::zones(self.db).await?;
            let owner = str_of(&finished, "userId").unwrap_or(self.user).to_owned();
            let tz = reminders::series_tz(self.db, zones, &owner).await?;
            let orphan = Orphan {
                id: str_of(&finished, "id").unwrap_or_default().to_owned(),
                user_id: owner,
                repeat: finished["repeat"].to_string(),
                due_ms: ms_of(&finished, "dueAt"),
                remind_ms: ms_of(&finished, "remindAt"),
            };
            reminders::spawn_next(self.db, zones, &orphan, &tz).await
        }
        .await;
        let id = str_of(&finished, "id").unwrap_or_default().to_owned();
        if let Ok(Some(next)) = &made {
            self.after_write_id(str_of(&finished, "userId").unwrap_or(self.user), next)
                .await;
        }
        match made {
            Ok(_) => match self.find(&id).await {
                Ok(Some(row)) => row,
                _ => finished,
            },
            Err(err) => {
                tracing::error!(%err, task_id = id, "Repeating to-do: next occurrence not made now; the sweep retries");
                finished
            }
        }
    }

    /// `nextOfSeries(gone, false, carry)` of a deleted active occurrence:
    /// the next one, told to its owner; a failure is logged (Node's
    /// `nextOfSeries` never throws; the sweep cannot heal a deleted row).
    pub(super) async fn next_after_delete(&self, gone: &Value, carry: &[reminders::Carry]) {
        let owner = str_of(gone, "userId").unwrap_or(self.user);
        let made = async {
            let zones = reminders::zones(self.db).await?;
            let tz = reminders::series_tz(self.db, zones, owner).await?;
            reminders::spawn_after_delete(self.db, zones, gone, &tz, carry).await
        }
        .await;
        match made {
            Ok(Some(next)) => self.after_write_id(owner, &next).await,
            Ok(None) => {}
            Err(err) => {
                tracing::error!(%err, task_id = str_of(gone, "id"), "Repeating to-do: next occurrence not made now; the sweep retries");
            }
        }
    }

    /// `wakeAfter` for a close: the wakeups of [`task_wakeups::dispatch`],
    /// awaited (Node detaches them; a failure is logged either way).
    pub(super) async fn wake_after(&self, closed: &Value, previous: &str, cause: Cause) {
        let s = |k: &str| str_of(closed, k).map(str::to_owned);
        let task = WakeTask {
            id: s("id").unwrap_or_default(),
            user_id: s("userId").unwrap_or_default(),
            workspace_id: s("workspaceId"),
            title: s("title").unwrap_or_default(),
            status: s("status").unwrap_or_default(),
            parent_id: s("parentId"),
            blocked_by: closed["blockedBy"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            updated_at_ms: ms_of(closed, "updatedAt"),
            assignee_kind: s("assigneeKind"),
            assignee_ref: s("assigneeRef"),
        };
        let space = self.space.map(|s| s.id.as_str());
        if let Err(err) = task_wakeups::dispatch(self.db, &task, previous, cause, space).await {
            tracing::error!(%err, task_id = task.id, "Task wakeups failed");
        }
    }

    /// `retractNextOccurrence`: take back `next_id` while it is provably
    /// untouched. When it went, its `sourceRef`.
    async fn retract_next(&self, predecessor: &str, next_id: &str) -> R<Option<Value>> {
        let mut tx = self.db.begin().await?;
        let fresh: Option<(bool, Option<String>)> = sqlx::query_as(
            "SELECT clock_timestamp() - created_at <= $2 * interval '1 millisecond', source_ref::text FROM tasks
              WHERE id = $1::uuid AND status = 'open' AND checked_out_by IS NULL AND updated_at = created_at
              FOR UPDATE",
        )
        .bind(next_id)
        .bind(RETRACT_WINDOW_MS)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((true, source)) = fresh else {
            return Ok(None);
        };
        // Steps and states made with the occurrence share its creation
        // millisecond and were never updated; no comment on any of them.
        let touched: bool = sqlx::query_scalar(
            "WITH n AS (SELECT date_trunc('milliseconds', created_at) AS at FROM tasks WHERE id = $1::uuid),
                  family AS (SELECT id FROM tasks WHERE id = $1::uuid OR parent_id = $1::uuid)
             SELECT EXISTS (SELECT 1 FROM task_comments WHERE task_id IN (SELECT id FROM family))
                 OR EXISTS (SELECT 1 FROM tasks s, n WHERE s.parent_id = $1::uuid AND (s.status <> 'open'
                    OR date_trunc('milliseconds', s.created_at) <> n.at
                    OR date_trunc('milliseconds', s.updated_at) <> date_trunc('milliseconds', s.created_at)))
                 OR EXISTS (SELECT 1 FROM task_user_state u, n WHERE u.task_id IN (SELECT id FROM family)
                    AND (date_trunc('milliseconds', u.created_at) <> n.at
                      OR date_trunc('milliseconds', u.updated_at) <> date_trunc('milliseconds', u.created_at)))",
        )
        .bind(next_id)
        .fetch_one(&mut *tx)
        .await?;
        if touched {
            return Ok(None);
        }
        for statement in [
            "DELETE FROM tasks WHERE parent_id = $1::uuid",
            "DELETE FROM tasks WHERE id = $1::uuid",
            "UPDATE tasks SET repeat_next_id = NULL WHERE id = $2::uuid AND repeat_next_id = $1::uuid",
        ] {
            sqlx::query(statement)
                .bind(next_id)
                .bind(predecessor)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Some(
            source
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null),
        ))
    }

    /// `waitingOnFor`: what `task` waits on, read in the scope.
    async fn waiting_on_for(&self, task: &Value) -> R<Waiting> {
        let id = str_of(task, "id").unwrap_or_default();
        let blocked: Vec<&str> = task["blockedBy"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM tasks t
              WHERE (t.parent_id = $3::uuid OR t.id = ANY($4::uuid[])) AND t.status IN ('open', 'in_progress')
                AND {}",
            self.reach("t")
        )))
        .bind(self.user)
        .bind(self.ws)
        .bind(id)
        .bind(&blocked)
        .fetch_all(self.db)
        .await?;
        let related = rows(&texts)?;
        Ok(waiting_on(task, &related.iter().collect::<Vec<_>>()))
    }

    /// `occurrenceStarted(task, now, fallback)`.
    async fn occurrence_started(&self, task: &Value, fallback: &str) -> R<bool> {
        Ok(self.occurrences_started(&[task], fallback).await?[0])
    }

    /// [`Self::occurrence_started`] for many tasks in one query: one
    /// round trip however many repeating rows there are.
    async fn occurrences_started(&self, tasks: &[&Value], fallback: &str) -> R<Vec<bool>> {
        let mut started = vec![true; tasks.len()];
        let mut at = Vec::new();
        let (mut dues, mut tzs) = (Vec::new(), Vec::new());
        for (i, task) in tasks.iter().enumerate() {
            let (Some(due), true) = (
                str_of(task, "dueAt"),
                task.get("repeat").is_some_and(|r| !r.is_null()),
            ) else {
                continue;
            };
            let zones = reminders::zones(self.db).await?; // cached after the first call
            let zone = task["repeat"]["tz"]
                .as_str()
                .filter(|z| reminders::is_valid_tz(zones, z))
                .unwrap_or(if reminders::is_valid_tz(zones, fallback) {
                    fallback
                } else {
                    "UTC"
                });
            at.push(i);
            dues.push(due);
            tzs.push(zone);
        }
        if at.is_empty() {
            return Ok(started);
        }
        let got: Vec<bool> = sqlx::query_scalar(
            "SELECT (d AT TIME ZONE z)::date <= (now() AT TIME ZONE z)::date
               FROM unnest($1::timestamptz[], $2::text[]) WITH ORDINALITY AS u(d, z, n) ORDER BY n",
        )
        .bind(&dues)
        .bind(&tzs)
        .fetch_all(self.db)
        .await?;
        for (i, ok) in at.into_iter().zip(got) {
            started[i] = ok;
        }
        Ok(started)
    }
}

/// `TaskCheckoutResult` / `TaskReleaseResult`.
pub(super) enum Claim {
    Ok(Value),
    NotFound,
    Conflict(Value, String),
    Blocked(Waiting),
    NotDue(String),
    /// A release of a task nobody holds: nothing written.
    Unheld(Value),
}

impl Scope<'_> {
    /// `checkout`: one conditional UPDATE; on a miss, why.
    pub(super) async fn checkout(
        &self,
        id: &str,
        actor: &str,
        run: Option<&str>,
        early: bool,
    ) -> R<Claim> {
        let Some(existing) = self.find(id).await? else {
            return Ok(Claim::NotFound);
        };
        self.can("write")?;
        let conflict = |t: &Value| {
            Claim::Conflict(
                t["checkedOutBy"].clone(),
                str_of(t, "status").unwrap_or_default().to_owned(),
            )
        };
        if !str_of(&existing, "status").is_some_and(is_active) {
            return Ok(conflict(&existing));
        }
        if !early && !self.occurrence_started(&existing, "UTC").await? {
            return Ok(Claim::NotDue(
                str_of(&existing, "dueAt").unwrap_or_default().to_owned(),
            ));
        }
        let started = if early { "TRUE" } else { OCCURRENCE_STARTED };
        let reach = self.reach("t");
        let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "UPDATE tasks t SET checked_out_by = $4, checked_out_at = now(), checkout_run_id = $5,
                    status = 'in_progress', updated_at = {NOW_MS}
              WHERE t.id = $3::uuid AND {reach}
                AND t.status IN ('open', 'in_progress') AND {started}
                AND (t.checked_out_by = $4 OR ({} AND {}))
             RETURNING {ROW_JSON}",
            lease_free(4),
            self.not_waiting()
        )))
        .bind(self.user)
        .bind(self.ws)
        .bind(id)
        .bind(actor)
        .bind(run)
        .fetch_optional(self.db)
        .await?;
        if let Some(text) = text {
            return self.claimed(&text).await;
        }
        let Some(current) = self.find(id).await? else {
            return Ok(Claim::NotFound);
        };
        if !str_of(&current, "status").is_some_and(is_active) {
            return Ok(conflict(&current));
        }
        let waiting = self.waiting_on_for(&current).await?;
        if !waiting.0.is_empty() || waiting.1 > 0 {
            return Ok(Claim::Blocked(waiting));
        }
        Ok(conflict(&current))
    }

    /// `release` by the holder (anyone with `force`, the owner clearing a
    /// dead agent's claim): back to open when it was being worked.
    pub(super) async fn release(&self, id: &str, actor: &str, force: bool) -> R<Claim> {
        if !is_uuid(id) {
            return Ok(Claim::NotFound);
        }
        self.can("write")?;
        let reach = self.reach("t");
        let holder = if force {
            ""
        } else {
            " AND t.checked_out_by = $4"
        };
        let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "UPDATE tasks t SET status = CASE WHEN t.status = 'in_progress' THEN 'open' ELSE t.status END,
                    checked_out_by = NULL, checked_out_at = NULL, checkout_run_id = NULL, updated_at = {NOW_MS}
              WHERE t.id = $3::uuid AND {reach}
                AND t.checked_out_by IS NOT NULL{holder}
             RETURNING {ROW_JSON}"
        )))
        .bind(self.user)
        .bind(self.ws)
        .bind(id)
        .bind(actor)
        .fetch_optional(self.db)
        .await?;
        if let Some(text) = text {
            return self.claimed(&text).await;
        }
        let Some(current) = self.find(id).await? else {
            return Ok(Claim::NotFound);
        };
        if current["checkedOutBy"].is_null() {
            return Ok(Claim::Unheld(current));
        }
        Ok(Claim::Conflict(
            current["checkedOutBy"].clone(),
            String::new(),
        ))
    }

    /// A claim or release that wrote: its owner hears it (`changed`).
    async fn claimed(&self, text: &str) -> R<Claim> {
        let row = rows(&[text.to_owned()])?.pop();
        if let Some(r) = &row {
            self.changed_row(r).await;
        }
        Ok(row.map_or(Claim::NotFound, Claim::Ok))
    }

    /// `auditTaskMutation` for an agent: best effort, logged on failure.
    async fn audit(&self, ctx: &ToolContext, task: &str, op: &str, change: &[String]) {
        let run = Some(ctx.session_id.as_str()).filter(|s| is_uuid(s));
        let details = json!({
            "taskId": task, "op": op, "change": change,
            "actor": { "kind": "agent", "id": ctx.agent_id }, "runId": run,
        });
        let written = sqlx::query(
            "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
             VALUES ($1::uuid, 'task_mutated', 'task', $2, $3::uuid, $4::jsonb)",
        )
        .bind(self.user)
        .bind(task)
        .bind(run)
        .bind(details.to_string())
        .execute(self.db)
        .await;
        if let Err(err) = written {
            tracing::warn!(%err, task_id = task, op, "Task audit write failed — mutation kept");
        }
    }

    /// `taskSourceRef` (personal): the session and its stored protection
    /// level and flow label. The in-memory level and label of a running
    /// session are the agent runtime's, not ported here.
    async fn source_ref(&self, session: &str) -> R<Value> {
        let mut level = 1_i64;
        let mut label = Map::new();
        if is_uuid(session) {
            let stored: Option<(Option<i16>, Option<String>)> = sqlx::query_as(
                "SELECT protection_level, flow_label::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid",
            )
            .bind(session)
            .bind(self.user)
            .fetch_optional(self.db)
            .await?;
            if let Some((l, flow)) = stored {
                level = level.max(i64::from(l.unwrap_or(1)));
                if let Some(Value::Object(f)) = flow.and_then(|f| serde_json::from_str(&f).ok()) {
                    label.extend(f);
                }
            }
        }
        Ok(json!({ "sessionId": session, "protectionLevel": level, "flowLabel": label }))
    }
}

// ── who the agent is ─────────────────────────────────────────────────────

/// `agentActor`: the identity a claim survives turns under.
fn agent_actor(ctx: &ToolContext) -> String {
    if let (Some(p), Some(n)) = (&ctx.pipeline_id, &ctx.node_key) {
        return format!("pipeline:{p}/{n}");
    }
    if !ctx.session_id.is_empty() {
        let role = if ctx.role.is_empty() {
            "agent"
        } else {
            &ctx.role
        };
        return format!("{role}@{}", ctx.session_id);
    }
    "agent".into()
}

/// `refusal`: why a guarded write came back empty.
fn refusal(current: Option<&Value>) -> Value {
    match current.map(|c| &c["checkedOutBy"]) {
        None => json!({ "error": "Task not found" }),
        Some(Value::String(h)) => {
            json!({ "error": format!("Task is checked out by {h}"), "holder": h })
        }
        Some(_) => json!({ "error": "Task changed while updating; try again" }),
    }
}

/// `changedTaskFields`: the keys `patch` changes on `existing` (all
/// non-empty ones for a create).
pub(super) fn changed_fields(patch: &Map<String, Value>, existing: Option<&Value>) -> Vec<String> {
    const BOOKKEEPING: [&str; 5] = ["id", "userId", "workspaceId", "createdAt", "updatedAt"];
    patch
        .iter()
        .filter(|(k, v)| {
            if BOOKKEEPING.contains(&k.as_str()) {
                return false;
            }
            match existing {
                None => !(v.is_null() || v.as_array().is_some_and(Vec::is_empty)),
                Some(e) => js::stringify(v) != js::stringify(e.get(*k).unwrap_or(&Value::Null)),
            }
        })
        .map(|(k, _)| k.clone())
        .collect()
}

fn now_iso() -> String {
    iso(Utc::now().timestamp_millis())
}

/// `completionPatch`.
pub(super) fn completion_patch(
    status: Option<&str>,
    was_completed: bool,
    patch: &mut Map<String, Value>,
) {
    match status {
        Some("done") if !was_completed => {
            patch.insert("completedAt".into(), json!(now_iso()));
        }
        Some(s) if !s.is_empty() && s != "done" && was_completed => {
            patch.insert("completedAt".into(), Value::Null);
        }
        _ => {}
    }
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `list_tasks`.
async fn list_tasks(s: &Scope<'_>, args: &Map<String, Value>) -> R<Value> {
    match args.get("view").and_then(Value::as_str) {
        Some("next") => return next_view(s, args).await,
        Some("today") => return today_view(s).await,
        _ => {}
    }
    let due_before = if args.get("dueToday").is_some_and(js::truthy) {
        // Known-issue fix: the end of today in the user's zone (Node: the
        // server's local zone).
        let tz = s.zone().await?;
        let zone = Zone { db: s.db, tz: &tz };
        let (_, days) = zone.day_bounds(Utc::now().timestamp_millis()).await?;
        Some(iso(days.end_of_today))
    } else {
        None
    };
    let status = args
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let category = args.get("category").and_then(Value::as_str).map(|c| {
        let c = js_trim(c);
        if c.is_empty() || c.to_lowercase() == "none" {
            String::new()
        } else {
            c.to_owned()
        }
    });
    let truthy_str = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    let filter = ListFilter {
        status: status.filter(|s| *s != "all"),
        statuses: if status.is_some() {
            None
        } else {
            Some(&ACTIVE)
        },
        category,
        assignee_kind: truthy_str("assigneeKind"),
        assignee_ref: truthy_str("assigneeRef"),
        due_before,
    };
    let list = s.list_raw(&filter, 200).await?;
    let active_filter = ListFilter {
        statuses: Some(&ACTIVE),
        ..ListFilter::default()
    };
    let active = s.list_raw(&active_filter, 5000).await?;
    let ids: Vec<&str> = list.iter().filter_map(|t| str_of(t, "id")).collect();
    let notes = s.linked_notes(&ids).await?;
    let viewed = s.with_state(list).await?;
    let lookup: Vec<&Value> = active.iter().collect();
    Ok(json!({ "tasks": summarize_tree(&viewed, &lookup, &notes) }))
}

/// `view: "next"`: `nextActions` with `workableOnly`.
async fn next_view(s: &Scope<'_>, args: &Map<String, Value>) -> R<Value> {
    let limit = args
        .get("limit")
        .and_then(js_number)
        .filter(|n| *n != 0.0 && !n.is_nan())
        .unwrap_or(10.0)
        .trunc()
        .clamp(1.0, 50.0);
    let tz = s.zone().await?;
    let zone = Zone { db: s.db, tz: &tz };
    let now = Utc::now().timestamp_millis();
    let scope = s.space.map(|sp| sp.rows("t"));
    let (rows, ranked, _) =
        next_actions(s.db, (s.user, s.ws), zone, now, false, scope.as_deref()).await?;
    let category = args.get("category").and_then(Value::as_str).map(js_trim);
    let tasks: Vec<&Value> = ranked.iter().map(|r| &rows[r.index]).collect();
    let started = s.occurrences_started(&tasks, &tz).await?;
    let mut picked = Vec::new();
    for (r, started) in ranked.iter().zip(started) {
        if !started {
            continue;
        }
        let task = &rows[r.index];
        let own = str_of(task, "category");
        let wanted = match category {
            None => true,
            Some(c) if c.is_empty() || c.to_lowercase() == "none" => own.is_none_or(str::is_empty),
            Some(c) => own == Some(c),
        };
        if wanted {
            picked.push(r);
        }
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    picked.truncate(limit as usize);
    let ids: Vec<&str> = picked
        .iter()
        .filter_map(|r| str_of(&rows[r.index], "id"))
        .collect();
    let notes = s.linked_notes(&ids).await?;
    let tasks: Vec<Value> = picked
        .iter()
        .map(|r| {
            let mut t = summarize(&rows[r.index], Some(&notes));
            t["bucket"] = json!(r.bucket);
            t["reason"] = json!(r.reason);
            t
        })
        .collect();
    Ok(json!({ "timezone": tz, "tasks": tasks }))
}

/// `view: "today"`: `todayParts` of the caller's active and done rows, and
/// yesterday's unfinished My Day picks.
#[allow(clippy::too_many_lines)] // todayParts and its sort orders, inline
async fn today_view(s: &Scope<'_>) -> R<Value> {
    let tz = s.zone().await?;
    let zone = Zone { db: s.db, tz: &tz };
    let now = Utc::now().timestamp_millis();
    let today = zone
        .walls(&[now])
        .await?
        .first()
        .map(|w| w.date.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    let none = super::Filter::default();
    let scope = s.space.map(|sp| sp.rows("t"));
    let active = list_own(
        s.db,
        (s.user, s.ws),
        &none,
        Statuses::Any(&ACTIVE),
        None,
        (5000, 0),
        false,
        scope.as_deref(),
    )
    .await?;
    let rows = list_own(
        s.db,
        (s.user, s.ws),
        &none,
        Statuses::Any(&["open", "in_progress", "done"]),
        None,
        (5000, 0),
        false,
        scope.as_deref(),
    )
    .await?;
    // `myDay`'s "earlier" suggestions: top-level, left in My Day before today.
    let mut earlier: Vec<&Value> = active
        .iter()
        .filter(|t| {
            str_of(t, "parentId").is_none_or(str::is_empty)
                && str_of(t, "myDayOn").is_some_and(|d| !d.is_empty() && d < today.as_str())
        })
        .collect();
    earlier.sort_by(|a, b| str_of(b, "myDayOn").cmp(&str_of(a, "myDayOn")));
    earlier.truncate(12);

    // `todayParts`: steps fold into their to-do.
    let ids: HashSet<&str> = rows.iter().filter_map(|t| str_of(t, "id")).collect();
    let top: Vec<&Value> = rows
        .iter()
        .filter(|t| str_of(t, "parentId").is_none_or(|p| !ids.contains(p)))
        .collect();
    let mut instants: Vec<i64> = Vec::new();
    for t in &top {
        instants.extend(ms_of(t, "dueAt"));
        instants.extend(ms_of(t, "completedAt"));
    }
    let days: HashMap<i64, String> = zone
        .walls(&instants)
        .await?
        .into_iter()
        .zip(&instants)
        .map(|(w, ms)| (*ms, w.date.format("%Y-%m-%d").to_string()))
        .collect();
    let day = |t: &Value, k: &str| ms_of(t, k).and_then(|ms| days.get(&ms).cloned());
    let (mut overdue, mut due, mut picked, mut done) = (vec![], vec![], vec![], vec![]);
    for t in top {
        let group = day(t, "dueAt").map(|d| d.cmp(&today));
        let in_my_day = str_of(t, "myDayOn") == Some(today.as_str());
        let status = str_of(t, "status").unwrap_or_default();
        if is_active(status) {
            match group {
                Some(std::cmp::Ordering::Less) => overdue.push(t),
                Some(std::cmp::Ordering::Equal) => due.push(t),
                _ if in_my_day => picked.push(t),
                _ => {}
            }
        } else if status == "done"
            && day(t, "completedAt").as_deref() == Some(today.as_str())
            && (in_my_day || group.is_some_and(|g| g != std::cmp::Ordering::Greater))
        {
            done.push(t);
        }
    }
    let f = |t: &Value, k: &str| t.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    #[allow(clippy::cast_precision_loss)]
    let at = |t: &Value, k: &str| ms_of(t, k).map(|m| m as f64);
    let cmp = |x: f64| x.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal);
    let manual = |a: &&Value, b: &&Value| {
        cmp(f(a, "sortOrder") - f(b, "sortOrder")).then_with(|| {
            cmp(at(b, "createdAt").unwrap_or(f64::NAN) - at(a, "createdAt").unwrap_or(f64::NAN))
        })
    };
    let by_due = |a: &&Value, b: &&Value| {
        cmp(at(a, "dueAt").unwrap_or(f64::NAN) - at(b, "dueAt").unwrap_or(f64::NAN))
            .then_with(|| manual(a, b))
    };
    overdue.sort_by(by_due);
    due.sort_by(by_due);
    picked.sort_by(manual);
    done.sort_by(|a, b| {
        cmp(at(b, "completedAt").unwrap_or(0.0) - at(a, "completedAt").unwrap_or(0.0)).then_with(
            || cmp(at(b, "createdAt").unwrap_or(f64::NAN) - at(a, "createdAt").unwrap_or(f64::NAN)),
        )
    });
    let shown: Vec<&str> = [&overdue, &due, &picked, &done, &earlier]
        .into_iter()
        .flatten()
        .filter_map(|t| str_of(t, "id"))
        .collect();
    let notes = s.linked_notes(&shown).await?;
    let list =
        |xs: &[&Value]| Value::Array(xs.iter().map(|t| summarize(t, Some(&notes))).collect());
    Ok(json!({
        "date": today, "timezone": tz,
        "overdue": list(&overdue), "dueToday": list(&due), "myDay": list(&picked),
        "doneToday": list(&done), "earlierMyDay": list(&earlier),
    }))
}

/// `create_task` (its `try`: every failure is answered as `{ error }`).
async fn create_task(s: &Scope<'_>, args: &Map<String, Value>, ctx: &ToolContext) -> R<Value> {
    // A sub-task made outside any workspace (a heartbeat) belongs where its
    // parent does, not in every workspace.
    let parent = id_or_null(args.get("parentId"));
    let inherited: Option<String> = match parent.as_str().filter(|p| is_uuid(p)) {
        Some(parent) if s.ws.is_none() && s.space.is_none() => sqlx::query_scalar(
            "SELECT workspace_id::text FROM tasks WHERE id = $1::uuid AND user_id = $2::uuid",
        )
        .bind(parent)
        .bind(s.user)
        .fetch_optional(s.db)
        .await?
        .flatten(),
        _ => None,
    };
    let s = &Scope {
        ws: s.ws.or(inherited.as_deref()),
        ..*s
    };
    let note = id_or_null(args.get("noteId"));
    let note = note.as_str();
    if let Some(note) = note {
        check_note(s, note).await?;
    }
    let mut values = Map::new();
    values.insert(
        "title".into(),
        args.get("title").cloned().unwrap_or(Value::Null),
    );
    values.insert(
        "notes".into(),
        args.get("notes").cloned().unwrap_or(Value::Null),
    );
    values.insert(
        "priority".into(),
        json!(clamp_priority(args.get("priority"))),
    );
    values.insert("category".into(), normalize_category(args.get("category")));
    values.insert("dueAt".into(), s.parse_due_at(args.get("dueAt")).await?);
    values.insert(
        "remindAt".into(),
        s.parse_remind_at(args.get("remindAt")).await?,
    );
    values.insert("estimate".into(), normalize_estimate(args.get("estimate")));
    values.insert("parentId".into(), id_or_null(args.get("parentId")));
    values.insert("blockedBy".into(), json!(id_list(args.get("blockedBy"))));
    values.insert("repeat".into(), s.repeat_of(args.get("repeat")).await?);
    assignee_patch(
        args.get("assigneeKind"),
        args.get("assigneeRef"),
        &mut values,
    )?;
    values.insert("source".into(), json!(normalize_source(args.get("source"))));
    if !ctx.session_id.is_empty() {
        values.insert("sourceRef".into(), s.source_ref(&ctx.session_id).await?);
    }
    let change = changed_fields(&values, None);
    let task = s.create(values).await?;
    let id = str_of(&task, "id").unwrap_or_default().to_owned();
    s.audit(ctx, &id, "create", &change).await;
    if let Some(note) = note {
        link_note(s, &id, note).await?;
    }
    let today = if args.get("myDay") == Some(&Value::Bool(true)) {
        Some(s.my_day_date().await?)
    } else {
        None
    };
    let important = (args.get("important") == Some(&Value::Bool(true))).then_some(true);
    let view = s
        .set_personal(&id, important, today.as_deref().map(Some), None)
        .await?;
    let notes = s.linked_notes(&[&id]).await?;
    Ok(json!({ "created": true, "task": summarize(view.as_ref().unwrap_or(&task), Some(&notes)) }))
}

/// `checkNewNoteLink` without an anchor: the caller's own note, in reach.
async fn check_note(s: &Scope<'_>, note: &str) -> R<()> {
    let found = is_uuid(note) && sqlx::query_scalar::<_, bool>(
            "SELECT TRUE FROM notes n WHERE n.id = $3::uuid AND n.user_id = $1::uuid
               AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = n.workspace_id AND pw.kind = 'personal'))
               AND ($2::uuid IS NULL OR n.workspace_id = $2::uuid OR n.workspace_id IS NULL)",
        )
        .bind(s.user)
        .bind(s.ws)
        .bind(note)
        .fetch_optional(s.db)
        .await?
        .is_some();
    if found {
        Ok(())
    } else {
        Err(Fail::msg("Note not found"))
    }
}

/// `linkNote` as an attachment (idempotent).
async fn link_note(s: &Scope<'_>, task: &str, note: &str) -> R<()> {
    check_note(s, note).await?;
    sqlx::query(
        "INSERT INTO task_note_links (task_id, note_id, anchor, created_by)
         VALUES ($1::uuid, $2::uuid, NULL, $3::uuid) ON CONFLICT DO NOTHING",
    )
    .bind(task)
    .bind(note)
    .bind(s.user)
    .execute(s.db)
    .await?;
    Ok(())
}

/// `notesAreProposals`: whether space `id` takes the agent's note changes as
/// proposals (`agentEditModeOf` is `suggest`).
async fn notes_are_proposals(db: &PgPool, id: &str) -> R<bool> {
    let mode: Option<String> = sqlx::query_scalar(
        "SELECT agent_edit_mode FROM workspaces WHERE id = $1::uuid AND kind = 'shared'",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    mode.map(|m| m == "suggest")
        .ok_or_else(|| Fail::msg("Space not found"))
}

/// `todos_from_note` (`makeTodosFromNote` in the caller's note scope): a
/// to-do of each task line that is not one yet, each line marked and
/// linked. Lines that cannot be marked, or a note that takes changes as
/// `proposals`, leave the to-dos linked as attachments, with a notice. In a
/// space the note is read and marked through the hub ([`SpaceScope::lines`]).
async fn todos_from_note(
    s: &Scope<'_>,
    args: &Map<String, Value>,
    ctx: &ToolContext,
    proposals: bool,
) -> R<Value> {
    // `Math.trunc(Number(n))`, finite and not negative.
    #[allow(clippy::cast_possible_truncation)]
    let wanted: Option<HashSet<i64>> = match args.get("lines") {
        Some(Value::Array(lines)) => Some(
            lines
                .iter()
                .filter_map(js_number)
                .map(f64::trunc)
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n as i64)
                .collect(),
        ),
        _ => None,
    };
    let source_ref = if ctx.session_id.is_empty() {
        None
    } else {
        Some(s.source_ref(&ctx.session_id).await?)
    };
    let note_id = args.get("noteId").map(js_string).unwrap_or_default();
    let Some((tasks, reason)) = make_from_note(
        s,
        &note_id,
        wanted.as_ref(),
        ("agent", source_ref),
        !proposals,
    )
    .await?
    else {
        return Ok(json!({ "error": "Note not found" }));
    };
    let change = ["title".to_owned(), "status".to_owned()];
    for task in &tasks {
        s.audit(
            ctx,
            str_of(task, "id").unwrap_or_default(),
            "create",
            &change,
        )
        .await;
    }
    let ids: Vec<&str> = tasks.iter().filter_map(|t| str_of(t, "id")).collect();
    let notes = s.linked_notes(&ids).await?;
    let mut out = json!({
        "created": tasks.len(),
        "tasks": tasks.iter().map(|t| summarize(t, Some(&notes))).collect::<Vec<_>>(),
        "linesMarked": reason.is_none(),
    });
    if let Some(why) = reason {
        out["notice"] = format!("The note's lines were not marked: {why}").into();
    }
    Ok(out)
}

/// `makeTodosFromNote(repos, noteId, { lines, markLines, source, sourceRef })`
/// in `s`: the to-dos made of the note's task lines (`wanted`, else every
/// unticked one) and why the lines were not marked, if they were not.
/// `None`: the note is not in the scope (`NoteLinkError` `not_found`).
pub(super) async fn make_from_note(
    s: &Scope<'_>,
    note_id: &str,
    wanted: Option<&HashSet<i64>>,
    (source, source_ref): (&str, Option<Value>),
    mark: bool,
) -> R<Option<(Vec<Value>, Option<String>)>> {
    let scope = notes_write::Scope {
        user: s.user,
        ws: s.ws,
    };
    // `repos.can('write')`, then `getById(repos.noteScope)`.
    s.can("write")?;
    let found = match s.space.and_then(SpaceScope::lines) {
        Some(hub) => hub.read(s.db, note_id).await?,
        None => notes_write::note_by_id(s.db, scope, note_id).await?,
    };
    let Some(note) = found else {
        return Ok(None);
    };
    let note_id = text(&note, "id");
    let known = note_lines::anchors_of(s.db, note_id).await?;
    let lines = note_lines::candidates(text(&note, "body"), &known, wanted);
    let mut tasks = vec![];
    let mut made = vec![];
    for line in &lines {
        let title = note_lines::title_from_line(&line.text)?;
        if title.is_empty() {
            continue;
        }
        let mut data = Map::new();
        data.insert("title".into(), title.into());
        let (status, done) = if line.checked {
            ("done", json!(now_iso()))
        } else {
            ("open", Value::Null)
        };
        data.insert("status".into(), status.into());
        data.insert("completedAt".into(), done);
        data.insert("source".into(), source.into());
        if let Some(r) = &source_ref {
            data.insert("sourceRef".into(), r.clone());
        }
        tasks.push(s.create(data).await?);
        made.push((line.line, note_lines::new_anchor()));
    }
    let reason = if tasks.is_empty() {
        None
    } else if mark {
        mark_lines(s, scope, note_id, &known, &tasks, &made, &lines).await?
    } else {
        for task in &tasks {
            put_link(s, str_of(task, "id"), note_id, None).await?;
        }
        Some(PROPOSALS.to_owned())
    };
    Ok(Some((tasks, reason)))
}

/// The links and marks of the to-dos [`make_from_note`] made (`made`:
/// each one's line and anchor): why the lines were not marked, if they
/// were not (the links are then attachments).
async fn mark_lines(
    s: &Scope<'_>,
    scope: notes_write::Scope<'_>,
    note_id: &str,
    known: &HashSet<String>,
    tasks: &[Value],
    made: &[(usize, String)],
    lines: &[note_lines::Candidate],
) -> R<Option<String>> {
    for (task, (_, anchor)) in tasks.iter().zip(made) {
        put_link(s, str_of(task, "id"), note_id, Some(anchor)).await?;
    }
    let change = |body: &str| note_lines::mark(body, known, made, lines);
    let wrote = match s.space.and_then(SpaceScope::lines) {
        Some(hub) => hub.write(s.db, note_id, |body| Some(change(body))).await,
        None => note_lines::write_marks(s.db, scope, note_id, change).await,
    };
    let why = match wrote {
        Ok(true) => return Ok(None),
        Ok(false) => "the note changed and the lines were not found".to_owned(),
        Err(err) => err.to_string(),
    };
    tracing::warn!(note_id, reason = %why, "To-dos made from a note: its lines could not be marked; linked as attachments");
    let ids: Vec<&str> = tasks.iter().filter_map(|t| str_of(t, "id")).collect();
    sqlx::query(
        "UPDATE task_note_links SET anchor = NULL WHERE note_id = $1::uuid AND task_id = ANY($2::uuid[])",
    )
    .bind(note_id)
    .bind(&ids)
    .execute(s.db)
    .await?;
    Ok(Some(why))
}

/// `putLink`: a taken anchor is left as it is, as Node's (its answer unread).
async fn put_link(s: &Scope<'_>, task: Option<&str>, note: &str, anchor: Option<&str>) -> R<()> {
    sqlx::query(
        "INSERT INTO task_note_links (task_id, note_id, anchor, created_by)
         VALUES ($1::uuid, $2::uuid, $3, $4::uuid) ON CONFLICT DO NOTHING",
    )
    .bind(task)
    .bind(note)
    .bind(anchor)
    .bind(s.user)
    .execute(s.db)
    .await?;
    Ok(())
}

/// One backlog item (`BacklogItem`).
struct Item {
    index: usize,
    title: String,
    notes: Value,
    category: Value,
    estimate: Value,
    priority: i64,
    due: Option<String>,
    parent: Option<usize>,
    blocked_indexes: Vec<usize>,
    blocked_ids: Vec<String>,
}

/// `RawItem`.
struct RawItem {
    title: String,
    detail: Option<String>,
    category: Option<String>,
    estimate: Option<String>,
    priority: Option<f64>,
    due: Option<String>,
    blocked_by: Vec<String>,
    children: Vec<RawItem>,
}

fn raw_item(input: &Value) -> Option<RawItem> {
    if let Value::String(s) = input {
        return Some(RawItem {
            title: js_trim(s).to_owned(),
            detail: None,
            category: None,
            estimate: None,
            priority: None,
            due: None,
            blocked_by: vec![],
            children: vec![],
        });
    }
    let empty = Map::new();
    let rec = match input {
        Value::Object(o) => o,
        Value::Array(_) => &empty,
        _ => return None,
    };
    let first = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| rec.get(*k).filter(|v| !v.is_null()))
    };
    let s = |k: &str| rec.get(k).and_then(Value::as_str).map(str::to_owned);
    let blocked_by = match first(&["blockedBy", "blocked_by", "dependsOn", "depends_on"]) {
        Some(Value::Array(a)) => a.iter().map(js_string).collect(),
        Some(Value::String(b)) => vec![b.clone()],
        _ => vec![],
    };
    let children = match first(&["children", "subtasks", "tasks"]) {
        Some(Value::Array(a)) => a.iter().filter_map(raw_item).collect(),
        _ => vec![],
    };
    Some(RawItem {
        title: js_trim(
            &rec.get("title")
                .filter(|t| !t.is_null())
                .map_or_else(String::new, js_string),
        )
        .to_owned(),
        detail: s("detail").or_else(|| s("notes")),
        category: s("category").or_else(|| s("phase")),
        estimate: s("estimate"),
        // Absent and `NaN` both clamp to 0.
        priority: rec
            .get("priority")
            .filter(|p| !p.is_null())
            .and_then(js_number),
        due: s("dueAt").or_else(|| s("due")),
        blocked_by,
        children,
    })
}

/// `\s+` → one space.
fn collapse_space(s: &str) -> String {
    let mut out = String::new();
    let mut in_space = false;
    for c in s.chars() {
        if js_ws(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// `parseBacklog`: validated, flattened items, or Node's error.
#[allow(clippy::too_many_lines)] // Node's walk and reference resolution, kept in one place
fn parse_backlog(raw: Option<&Value>) -> Result<Vec<Item>, String> {
    fn walk<'a>(
        node: &'a RawItem,
        parent: Option<usize>,
        inherited: &Value,
        depth: usize,
        flat: &mut Vec<(&'a RawItem, Item)>,
    ) -> Result<(), String> {
        if depth > 10 {
            return Err("Items nest deeper than 10 levels.".into());
        }
        if node.title.is_empty() {
            return Err(format!("Item {} has no title.", flat.len() + 1));
        }
        if flat.len() >= 500 {
            return Err("More than 500 items in one call.".into());
        }
        let own = normalize_category(node.category.as_ref().map(|c| json!(c)).as_ref());
        let category = if own.is_null() {
            inherited.clone()
        } else {
            own
        };
        let detail = node
            .detail
            .as_deref()
            .map(js_trim)
            .filter(|d| !d.is_empty());
        #[allow(clippy::cast_possible_truncation)]
        let priority = node
            .priority
            .filter(|p| p.is_finite())
            .map_or(0, |p| p.trunc().clamp(0.0, 3.0) as i64);
        let index = flat.len() + 1;
        let item = Item {
            index,
            title: slice16(&collapse_space(&node.title), 500).to_owned(),
            notes: detail.map_or(Value::Null, |d| json!(slice16(d, 10_000))),
            category: category.clone(),
            estimate: normalize_estimate(node.estimate.as_ref().map(|e| json!(e)).as_ref()),
            priority,
            due: node
                .due
                .as_deref()
                .map(js_trim)
                .filter(|d| !d.is_empty())
                .map(str::to_owned),
            parent,
            blocked_indexes: vec![],
            blocked_ids: vec![],
        };
        flat.push((node, item));
        for child in &node.children {
            walk(child, Some(index), &category, depth + 1, flat)?;
        }
        Ok(())
    }
    let roots: Vec<RawItem> = raw
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(raw_item)
        .collect();
    if roots.is_empty() {
        return Err("No items with a title were provided.".into());
    }
    let mut flat: Vec<(&RawItem, Item)> = Vec::new();
    for root in &roots {
        walk(root, None, &Value::Null, 0, &mut flat)?;
    }
    let mut by_title: HashMap<String, usize> = HashMap::new();
    for (_, item) in &flat {
        by_title
            .entry(item.title.to_lowercase())
            .or_insert(item.index);
    }
    let count = flat.len();
    for (node, item) in &mut flat {
        for r in node.blocked_by.iter().map(|r| js_trim(r)) {
            if r.is_empty() {
                continue;
            }
            let digits = r.strip_prefix('#').unwrap_or(r);
            let index = if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                digits.parse::<usize>().ok().or(Some(usize::MAX))
            } else if is_uuid(r) {
                if !item.blocked_ids.iter().any(|b| b == r) {
                    item.blocked_ids.push(r.to_owned());
                }
                continue;
            } else {
                by_title.get(&r.to_lowercase()).copied()
            };
            let Some(index) = index.filter(|i| (1..=count).contains(i)) else {
                return Err(format!(
                    "Item {} (\"{}\") is blocked by \"{r}\", which is not an item in this list, a #position, or a task id.",
                    item.index, item.title
                ));
            };
            if index != item.index && !item.blocked_indexes.contains(&index) {
                item.blocked_indexes.push(index);
            }
        }
    }
    Ok(flat.into_iter().map(|(_, i)| i).collect())
}

/// `add_tasks`: parse, write, link, and audit every row written either way.
async fn add_tasks(s: &Scope<'_>, args: &Map<String, Value>, ctx: &ToolContext) -> Value {
    let items = match parse_backlog(args.get("items")) {
        Ok(items) => items,
        Err(error) => return json!({ "error": error }),
    };
    let mut created: Vec<(String, Vec<String>)> = Vec::new();
    let answer = add_backlog(s, &items, args, ctx, &mut created).await;
    for (task, change) in &created {
        s.audit(ctx, task, "create", change).await;
    }
    match answer {
        Ok(added) => json!({
            "added": added.len(),
            "tasks": added.iter().map(|(index, t)| {
                let mut out = Map::new();
                out.insert("index".into(), json!(index));
                if let Value::Object(m) = summarize(t, None) {
                    out.extend(m);
                }
                Value::Object(out)
            }).collect::<Vec<_>>(),
        }),
        Err(f) => json!({ "error": f.message() }),
    }
}

/// `addBacklog`: parents first, then the dependencies in a second pass.
async fn add_backlog(
    s: &Scope<'_>,
    items: &[Item],
    args: &Map<String, Value>,
    ctx: &ToolContext,
    created: &mut Vec<(String, Vec<String>)>,
) -> R<Vec<(usize, Value)>> {
    let source = normalize_source(args.get("source"));
    let source_ref = if ctx.session_id.is_empty() {
        None
    } else {
        Some(s.source_ref(&ctx.session_id).await?)
    };
    let mut existing: Vec<String> = Vec::new();
    for id in items.iter().flat_map(|i| &i.blocked_ids) {
        if !existing.contains(id) {
            existing.push(id.clone());
        }
    }
    if !existing.is_empty() {
        let owned = s.owned_ids(&existing).await?;
        if let Some(missing) = existing.iter().find(|id| !owned.contains(*id)) {
            return Err(Fail::msg(format!("Blocking task not found: {missing}")));
        }
    }
    let mut ids: HashMap<usize, String> = HashMap::new();
    let mut added: Vec<(usize, Value)> = Vec::new();
    for item in items {
        let due = match &item.due {
            Some(d) => s.parse_due_at(Some(&json!(d))).await?,
            None => Value::Null,
        };
        let mut values = Map::new();
        values.insert("title".into(), json!(item.title));
        values.insert("notes".into(), item.notes.clone());
        values.insert("category".into(), item.category.clone());
        values.insert("estimate".into(), item.estimate.clone());
        values.insert("priority".into(), json!(item.priority));
        values.insert("dueAt".into(), due);
        let parent = item.parent.and_then(|p| ids.get(&p).cloned());
        values.insert("parentId".into(), parent.map_or(Value::Null, Value::String));
        values.insert("source".into(), json!(source));
        if let Some(r) = &source_ref {
            values.insert("sourceRef".into(), r.clone());
        }
        let task = s.create(values.clone()).await?;
        let id = str_of(&task, "id").unwrap_or_default().to_owned();
        let mut audited = values;
        let blockers: Vec<Value> = item
            .blocked_indexes
            .iter()
            .map(|i| json!(i))
            .chain(item.blocked_ids.iter().map(|b| json!(b)))
            .collect();
        audited.insert("blockedBy".into(), Value::Array(blockers));
        created.push((id.clone(), changed_fields(&audited, None)));
        ids.insert(item.index, id);
        added.push((item.index, task));
    }
    for (index, task) in &mut added {
        let item = &items[*index - 1];
        let mut blocked: Vec<String> = item
            .blocked_indexes
            .iter()
            .filter_map(|i| ids.get(i).cloned())
            .collect();
        blocked.extend(item.blocked_ids.iter().cloned());
        if blocked.is_empty() {
            continue;
        }
        let id = str_of(task, "id").unwrap_or_default().to_owned();
        let mut patch = Map::new();
        patch.insert("blockedBy".into(), json!(blocked));
        if let Some(updated) = s.update(&id, patch, None).await? {
            *task = updated;
        }
    }
    Ok(added)
}

/// `update_task`: the lookup throws; the rest is answered as `{ error }`.
async fn update_task(s: &Scope<'_>, args: &Map<String, Value>, ctx: &ToolContext) -> R<Value> {
    let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
    let Some(existing) = s.find(id).await? else {
        return Ok(json!({ "error": "Task not found" }));
    };
    Ok(update_existing(s, args, ctx, id, &existing)
        .await
        .unwrap_or_else(|f| json!({ "error": f.message() })))
}

async fn update_existing(
    s: &Scope<'_>,
    args: &Map<String, Value>,
    ctx: &ToolContext,
    id: &str,
    existing: &Value,
) -> R<Value> {
    let status = args.get("status").and_then(Value::as_str);
    let mut patch = Map::new();
    for k in ["title", "notes", "status"] {
        if let Some(v) = args.get(k) {
            patch.insert(k.into(), v.clone());
        }
    }
    if args.contains_key("priority") {
        patch.insert(
            "priority".into(),
            json!(clamp_priority(args.get("priority"))),
        );
    }
    if args.contains_key("category") {
        patch.insert("category".into(), normalize_category(args.get("category")));
    }
    if args.contains_key("dueAt") {
        patch.insert("dueAt".into(), s.parse_due_at(args.get("dueAt")).await?);
    }
    if args.contains_key("remindAt") {
        patch.insert(
            "remindAt".into(),
            s.parse_remind_at(args.get("remindAt")).await?,
        );
    }
    if args.contains_key("estimate") {
        patch.insert("estimate".into(), normalize_estimate(args.get("estimate")));
    }
    if args.contains_key("parentId") {
        patch.insert("parentId".into(), id_or_null(args.get("parentId")));
    }
    if args.contains_key("blockedBy") {
        patch.insert("blockedBy".into(), json!(id_list(args.get("blockedBy"))));
    }
    if args.contains_key("repeat") {
        patch.insert("repeat".into(), s.repeat_of(args.get("repeat")).await?);
    }
    assignee_patch(
        args.get("assigneeKind"),
        args.get("assigneeRef"),
        &mut patch,
    )?;
    let was_completed = !existing["completedAt"].is_null();
    completion_patch(status, was_completed, &mut patch);
    let actor = agent_actor(ctx);
    let Some(task) = s.update(id, patch.clone(), Some(&actor)).await? else {
        return Ok(refusal(s.find(id).await?.as_ref()));
    };
    let change = changed_fields(&patch, Some(existing));
    if !change.is_empty() {
        let op = if status == Some("done") && str_of(existing, "status") != Some("done") {
            "complete"
        } else {
            "update"
        };
        s.audit(ctx, id, op, &change).await;
    }
    let important = args.get("important").and_then(Value::as_bool);
    let my_day = match args.get("myDay").and_then(Value::as_bool) {
        Some(true) => Some(Some(s.my_day_date().await?)),
        Some(false) => Some(None),
        None => None,
    };
    let task_id = str_of(&task, "id").unwrap_or(id).to_owned();
    let view = if important.is_some() || my_day.is_some() {
        s.set_personal(
            &task_id,
            important,
            my_day.as_ref().map(Option::as_deref),
            None,
        )
        .await?
    } else {
        s.with_state(vec![task.clone()]).await?.pop()
    };
    Ok(json!({ "updated": true, "task": summarize(view.as_ref().unwrap_or(&task), None) }))
}

/// `complete_task`: idempotent; a repeating task's next occurrence too.
async fn complete_task(s: &Scope<'_>, args: &Map<String, Value>, ctx: &ToolContext) -> R<Value> {
    let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
    let Some(existing) = s.find(id).await? else {
        return Ok(json!({ "error": "Task not found" }));
    };
    let mut patch = Map::new();
    patch.insert("status".into(), json!("done"));
    completion_patch(Some("done"), !existing["completedAt"].is_null(), &mut patch);
    let actor = agent_actor(ctx);
    let Some(task) = s.update(id, patch.clone(), Some(&actor)).await? else {
        return Ok(refusal(s.find(id).await?.as_ref()));
    };
    if str_of(&existing, "status") != Some("done") {
        s.audit(
            ctx,
            id,
            "complete",
            &changed_fields(&patch, Some(&existing)),
        )
        .await;
    }
    let next = match str_of(&task, "repeatNextId") {
        Some(n) if Some(n) != str_of(&existing, "repeatNextId") => s.find(n).await?,
        _ => None,
    };
    let mut out = json!({ "completed": true, "task": summarize(&task, None) });
    if let Some(next) = next {
        out["next"] = summarize(&next, None);
    }
    Ok(out)
}

/// `checkout_task`.
async fn checkout_task(s: &Scope<'_>, args: &Map<String, Value>, ctx: &ToolContext) -> R<Value> {
    let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
    let actor = agent_actor(ctx);
    let holder_error = |h: &Value| match h {
        Value::String(h) => format!("Task is checked out by {h}"),
        _ => "Task is checked out by null".into(),
    };
    if args.get("release").is_some_and(js::truthy) {
        return Ok(match s.release(id, &actor, false).await? {
            Claim::Ok(t) | Claim::Unheld(t) => {
                json!({ "released": true, "task": summarize(&t, None) })
            }
            Claim::Conflict(h, _) => json!({ "error": holder_error(&h), "holder": h }),
            _ => json!({ "error": "Task not found" }),
        });
    }
    let run = Some(ctx.agent_id.as_str()).filter(|r| !r.is_empty());
    let early = args.get("now") == Some(&Value::Bool(true));
    Ok(match s.checkout(id, &actor, run, early).await? {
        Claim::Ok(t) => json!({ "checkedOut": true, "task": summarize(&t, None) }),
        Claim::NotFound | Claim::Unheld(_) => json!({ "error": "Task not found" }),
        Claim::Blocked(w) => json!({
            "error": format!("Task is blocked: {}", waiting_reason(&w).unwrap_or_else(|| "null".into())),
            "blocked": true,
        }),
        Claim::NotDue(due) => json!({
            "error": format!("This occurrence of a repeating task is not due until {due}. Leave it until then unless the user asked for it now; if they did, check it out again with now: true."),
            "notDue": true,
        }),
        Claim::Conflict(h, status) => {
            let error = if h.is_string() {
                holder_error(&h)
            } else {
                format!("Task is {status}")
            };
            json!({ "error": error, "holder": h })
        }
    })
}

/// `add_task_comment`.
async fn add_task_comment(s: &Scope<'_>, args: &Map<String, Value>, ctx: &ToolContext) -> R<Value> {
    let body = match args.get("body") {
        Some(Value::String(b)) => slice16(js_trim(b), 10_000),
        _ => "",
    };
    if body.is_empty() {
        return Ok(json!({ "error": "Comment body is required" }));
    }
    let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
    let Some(task) = s.find(id).await? else {
        return Ok(json!({ "error": "Task not found" }));
    };
    s.can("comment")?;
    // In a space the comment is the member's; personally the task owner's.
    let author = if s.space.is_some() {
        s.user
    } else {
        str_of(&task, "userId").unwrap_or(s.user)
    };
    let (cid, text, at): (String, String, String) = sqlx::query_as(concat!(
        "INSERT INTO task_comments (task_id, user_id, author_kind, author_ref, body)
         VALUES ($1::uuid, $2::uuid, 'agent', $3, $4)
         RETURNING id::text, body, ",
        iso!("created_at")
    ))
    .bind(id)
    .bind(author)
    .bind(agent_actor(ctx))
    .bind(body)
    .fetch_one(s.db)
    .await?;
    s.changed_row(&task).await;
    Ok(json!({ "commented": true, "comment": { "id": cid, "body": text, "createdAt": at } }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_failure_reads_as_drizzle() {
        let want: String = serde_json::from_str(include_str!(
            "../../../tests/fixtures/node-recordings/35-task-insert-error.json"
        ))
        .unwrap();
        let data = json!({ "title": "a\u{0}b", "notes": null, "priority": 0, "category": null,
            "repeat": null, "dueAt": null, "remindAt": null, "estimate": null, "parentId": null,
            "blockedBy": [], "source": "user" });
        let got = drizzle_insert("<uuid:5>", Some("<uuid:6>"), data.as_object().unwrap());
        assert_eq!(got, want);
    }

    #[test]
    fn completion_timestamp_survives_repeated_completion_and_clears_on_reopen() {
        let mut first = Map::new();
        completion_patch(Some("done"), false, &mut first);
        let stamped = first["completedAt"].as_str().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(stamped).is_ok());

        for status in [None, Some(""), Some("done")] {
            let mut patch = Map::new();
            completion_patch(status, true, &mut patch);
            assert!(!patch.contains_key("completedAt"), "{status:?}");
        }
        for status in ["open", "in_progress", "archived"] {
            let mut patch = Map::new();
            completion_patch(Some(status), true, &mut patch);
            assert_eq!(patch.get("completedAt"), Some(&Value::Null));
            let mut never_completed = Map::new();
            completion_patch(Some(status), false, &mut never_completed);
            assert!(never_completed.is_empty());
        }
    }

    #[test]
    fn checkout_identity_prefers_pipeline_node_and_survives_agent_restarts() {
        let mut ctx = ToolContext {
            session_id: "session".into(),
            role: "reviewer".into(),
            agent_id: "first-run".into(),
            ..ToolContext::default()
        };
        assert_eq!(agent_actor(&ctx), "reviewer@session");
        ctx.agent_id = "restarted-run".into();
        assert_eq!(agent_actor(&ctx), "reviewer@session");
        ctx.pipeline_id = Some("pipeline".into());
        // A pipeline without its node still uses the session identity.
        assert_eq!(agent_actor(&ctx), "reviewer@session");
        ctx.node_key = Some("node".into());
        assert_eq!(agent_actor(&ctx), "pipeline:pipeline/node");
        ctx.pipeline_id = None;
        ctx.role.clear();
        assert_eq!(agent_actor(&ctx), "agent@session");
        ctx.session_id.clear();
        assert_eq!(agent_actor(&ctx), "agent");
    }

    #[test]
    fn repeat_arg_reads_every_n_units() {
        assert_eq!(
            repeat_arg(Some(&json!(" Every 2 Weeks "))),
            json!({ "unit": "week", "interval": 2 })
        );
        assert_eq!(
            repeat_arg(Some(&json!("every 3 day"))),
            json!({ "unit": "day", "interval": 3 })
        );
        assert_eq!(
            repeat_arg(Some(&json!("every 1000 days"))),
            json!("every 1000 days")
        );
        assert_eq!(repeat_arg(Some(&json!("everyday"))), json!("everyday"));
        assert_eq!(repeat_arg(Some(&json!("NONE"))), Value::Null);
        assert_eq!(repeat_arg(None), Value::Null);
        assert_eq!(repeat_arg(Some(&json!(5))), json!(5));
    }

    #[test]
    fn date_only_rolls_over_like_date_utc() {
        assert_eq!(
            date_only(" 2026-02-30 "),
            NaiveDate::from_ymd_opt(2026, 3, 2)
        );
        assert_eq!(date_only("2026-13-01"), NaiveDate::from_ymd_opt(2027, 1, 1));
        assert_eq!(
            date_only("2026-00-00"),
            NaiveDate::from_ymd_opt(2025, 11, 30)
        );
        assert_eq!(date_only("2026-1-01"), None);
        assert_eq!(date_only("2026-01-01T00:00"), None);
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn backlog_parses_like_node() {
        let items = parse_backlog(Some(&json!([
            { "title": "Phase  A", "phase": "P1", "children": ["a1", { "title": "a2", "blockedBy": ["#2", "A1", "#3"] }] },
            { "title": "B", "dependsOn": "phase a", "priority": "2.9" },
        ])))
        .unwrap();
        let summary: Vec<(usize, &str, Option<usize>, Vec<usize>, i64)> = items
            .iter()
            .map(|i| {
                (
                    i.index,
                    i.title.as_str(),
                    i.parent,
                    i.blocked_indexes.clone(),
                    i.priority,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, "Phase A", None, vec![], 0),
                (2, "a1", Some(1), vec![], 0),
                (3, "a2", Some(1), vec![2], 0),
                (4, "B", None, vec![1], 2),
            ]
        );
        assert_eq!(items[2].category, json!("P1"));
        assert_eq!(
            parse_backlog(Some(&json!([{ "title": "x", "blockedBy": ["nope"] }]))).err(),
            Some("Item 1 (\"x\") is blocked by \"nope\", which is not an item in this list, a #position, or a task id.".into())
        );
        assert_eq!(
            parse_backlog(Some(&json!("x"))).err(),
            Some("No items with a title were provided.".into())
        );
        assert_eq!(
            parse_backlog(Some(&json!([[]]))).err(),
            Some("Item 1 has no title.".into())
        );
    }

    #[test]
    fn assignee_patch_follows_node() {
        let run = |k: Option<Value>, r: Option<Value>| {
            let mut m = Map::new();
            assignee_patch(k.as_ref(), r.as_ref(), &mut m)
                .map(|()| Value::Object(m))
                .map_err(Fail::message)
        };
        assert_eq!(run(None, None), Ok(json!({})));
        assert_eq!(
            run(Some(json!("")), None),
            Ok(json!({ "assigneeKind": null, "assigneeRef": null }))
        );
        assert_eq!(
            run(None, Some(json!("x"))),
            Err("assigneeKind is required with assigneeRef".into())
        );
        assert_eq!(
            run(Some(json!("team")), Some(json!("x"))),
            Err("Invalid assigneeKind \"team\" — expected user | role | node".into())
        );
        assert_eq!(
            run(Some(json!("role")), Some(json!("  "))),
            Err("assigneeRef is required with assigneeKind".into())
        );
        assert_eq!(
            run(Some(json!("role")), Some(json!(" pm "))),
            Ok(json!({ "assigneeKind": "role", "assigneeRef": "pm" }))
        );
    }

    #[test]
    fn changed_fields_compare_json() {
        let existing = json!({ "priority": 2, "dueAt": null, "blockedBy": [] });
        let mut patch = Map::new();
        patch.insert("priority".into(), json!(2));
        patch.insert("dueAt".into(), json!("2026-01-01T00:00:00.000Z"));
        patch.insert("blockedBy".into(), json!([]));
        assert_eq!(changed_fields(&patch, Some(&existing)), vec!["dueAt"]);
        assert_eq!(changed_fields(&patch, None), vec!["priority", "dueAt"]);
    }

    #[test]
    fn clamp_priority_parses_like_parse_int() {
        assert_eq!(clamp_priority(Some(&json!(2.9))), 2);
        assert_eq!(clamp_priority(Some(&json!("7x"))), 3);
        assert_eq!(clamp_priority(Some(&json!(true))), 0);
        assert_eq!(clamp_priority(Some(&json!(-1))), 0);
        assert_eq!(clamp_priority(None), 0);
    }
}
