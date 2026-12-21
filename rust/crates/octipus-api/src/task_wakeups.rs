//! Task dependency wakeups (src/core/tasks/wakeups.ts) and their
//! cross-process bridge (src/core/tasks/wakeup-bridge.ts).
//!
//! When a task leaves the active set, [`dispatch`] decides which tasks it
//! woke ([`compute_wakeups`]: `task.unblocked`, `task.children_completed`),
//! files one notification per woken task and recipient, marks the woken
//! role-assigned tasks' heartbeat hooks due (`markRoleHeartbeatDue`), then
//! `pg_notify`s the ids on `octipus_task_wakeups` in Node's wire format.
//! Node treats such a payload as remote and does nothing with it in the
//! database (core/heartbeat.ts `onRoleTaskWakeup`), so a Rust-originated
//! wakeup has its side effects exactly once, here.
//!
//! [`run_listener`] is the other direction, for the process that owns the
//! role heartbeats (plan item 3d-3): with `OCTIPUS_CRON_OWNER=rust` Node runs
//! with `OCTIPUS_BACKGROUND_WORKERS=off`, so its own wakeups still file their
//! notifications but no longer mark role heartbeats; the listener marks them
//! from the relayed ids. Payloads of this process are skipped.
//!
//! Not ported here: Node's in-process close listeners (`onTaskClosed`, the
//! chat notice of a taken task) and the live WebSocket push of the stored
//! notification; both go with the gateway and channels (items 3j, 4a).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;

use octipus_db::pubsub::Subscriber;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::pipeline::workspace::is_uuid;

pub const TASK_WAKEUP_CHANNEL: &str = "octipus_task_wakeups";
/// Largest payload one NOTIFY carries (Node's `MAX_PAYLOAD_BYTES`).
pub const MAX_PAYLOAD_BYTES: usize = 4000;
const LISTEN_RETRY_INITIAL: Duration = Duration::from_secs(5);
const LISTEN_RETRY_MAX: Duration = Duration::from_mins(5);

/// This process's id on the channel (`PROCESS_ORIGIN`).
pub fn process_origin() -> &'static str {
    static ORIGIN: OnceLock<String> = OnceLock::new();
    ORIGIN.get_or_init(|| {
        octipus_security::crypto::generate_token::<16>().map_or_else(
            |_| format!("rust-{}", std::process::id()),
            |t| format!("rust-{t}"),
        )
    })
}

const ACTIVE: [&str; 2] = ["open", "in_progress"];

fn is_active(status: &str) -> bool {
    ACTIVE.contains(&status)
}

/// A `tasks` row as the wakeup rule reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeTask {
    pub id: String,
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub title: String,
    pub status: String,
    pub parent_id: Option<String>,
    pub blocked_by: Vec<String>,
    /// `updatedAt` in epoch milliseconds (a JS `Date`).
    pub updated_at_ms: Option<i64>,
    pub assignee_kind: Option<String>,
    pub assignee_ref: Option<String>,
}

/// [`COLUMNS`] as read.
type Row = (
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Vec<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

impl From<Row> for WakeTask {
    fn from(r: Row) -> Self {
        Self {
            id: r.0,
            user_id: r.1,
            workspace_id: r.2,
            title: r.3,
            status: r.4,
            parent_id: r.5,
            blocked_by: r.6,
            updated_at_ms: r.7,
            assignee_kind: r.8,
            assignee_ref: r.9,
        }
    }
}

const COLUMNS: &str =
    "t.id::text AS id, t.user_id::text AS user_id, t.workspace_id::text AS workspace_id,
    t.title, t.status, t.parent_id::text AS parent_id, t.blocked_by::text[] AS blocked_by,
    floor(extract(epoch FROM t.updated_at) * 1000)::bigint AS updated_at_ms,
    t.assignee_kind, t.assignee_ref";

/// `notInSharedWorkspace` on `t.workspace_id`.
const PERSONAL: &str = "(t.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = t.workspace_id AND pw.kind = 'personal'))";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Unblocked,
    ChildrenCompleted,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Unblocked => "task.unblocked",
            Self::ChildrenCompleted => "task.children_completed",
        }
    }
    fn wire(self) -> &'static str {
        match self {
            Self::Unblocked => "u",
            Self::ChildrenCompleted => "c",
        }
    }
}

/// How the triggering task left the active set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Closed,
    Deleted,
}

impl Cause {
    fn name(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Deleted => "deleted",
        }
    }
}

/// `TaskWakeupEvent` without the in-memory `remote` flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub kind: Kind,
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub task_id: String,
    pub title: String,
    pub triggered_by: String,
    pub cause: Cause,
}

/// `closedAfter`: the (updatedAt, id) order on closes.
fn closed_after(a: &WakeTask, b: &WakeTask) -> bool {
    let (ta, tb) = (a.updated_at_ms.unwrap_or(0), b.updated_at_ms.unwrap_or(0));
    if ta == tb { a.id > b.id } else { ta > tb }
}

fn is_latest_closed<'a>(
    subject: &WakeTask,
    candidates: impl IntoIterator<Item = Option<&'a WakeTask>>,
) -> bool {
    candidates.into_iter().flatten().all(|other| {
        other.id == subject.id || is_active(&other.status) || closed_after(subject, other)
    })
}

/// `waitingOn`: (active blockers known to the lookup, active children).
fn waiting_on(task: &WakeTask, lookup: &HashMap<&str, &WakeTask>) -> (usize, usize) {
    let blockers = task
        .blocked_by
        .iter()
        .filter(|id| **id != task.id)
        .filter(|id| {
            lookup
                .get(id.as_str())
                .is_some_and(|b| is_active(&b.status))
        })
        .count();
    let children = lookup
        .values()
        .filter(|o| {
            o.parent_id.as_deref() == Some(&task.id) && o.id != task.id && is_active(&o.status)
        })
        .count();
    (blockers, children)
}

/// `computeWakeups`: the tasks `closed` leaving the active set woke, given
/// the rows around it. `unknown_ids` are unreadable blockers (they block).
#[must_use]
pub fn compute_wakeups<'a>(
    closed: &'a WakeTask,
    previous_status: &str,
    rows: &'a [WakeTask],
    unknown_ids: &[String],
) -> (Vec<&'a WakeTask>, Option<&'a WakeTask>) {
    if !is_active(previous_status) || is_active(&closed.status) {
        return (Vec::new(), None);
    }
    let unknown: Vec<WakeTask> = unknown_ids
        .iter()
        .map(|id| WakeTask {
            id: id.clone(),
            user_id: String::new(),
            workspace_id: None,
            title: "(unknown)".into(),
            status: "open".into(),
            parent_id: None,
            blocked_by: Vec::new(),
            updated_at_ms: None,
            assignee_kind: None,
            assignee_ref: None,
        })
        .collect();
    let mut lookup: HashMap<&str, &WakeTask> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
    for u in &unknown {
        lookup.entry(u.id.as_str()).or_insert(u);
    }
    lookup.insert(closed.id.as_str(), closed);

    let mut unblocked: Vec<&WakeTask> = Vec::new();
    for row in rows {
        if row.id == closed.id || !is_active(&row.status) || !row.blocked_by.contains(&closed.id) {
            continue;
        }
        if waiting_on(row, &lookup).0 > 0 {
            continue;
        }
        if is_latest_closed(
            closed,
            row.blocked_by
                .iter()
                .map(|id| lookup.get(id.as_str()).copied()),
        ) {
            unblocked.push(row);
        }
    }

    let parent = closed
        .parent_id
        .as_deref()
        .and_then(|p| rows.iter().find(|r| r.id == p));
    let children_completed = parent.filter(|parent| {
        parent.id != closed.id
            && is_active(&parent.status)
            && waiting_on(parent, &lookup).1 == 0
            && is_latest_closed(
                closed,
                lookup
                    .values()
                    .filter(|r| r.parent_id.as_deref() == Some(&parent.id))
                    .map(|r| Some(*r)),
            )
    });
    (unblocked, children_completed)
}

/// `Map.set`: a later copy replaces the earlier one in place.
fn put(rows: &mut Vec<WakeTask>, row: WakeTask) {
    match rows.iter_mut().find(|r| r.id == row.id) {
        Some(slot) => *slot = row,
        None => rows.push(row),
    }
}

/// `ScopedTaskRepo.wakeupContext`: the candidate rows in the task's scope
/// (a space's tasks with `space`, else the owner's personal ones).
///
/// # Errors
/// The database error.
pub async fn wakeup_context(
    db: &PgPool,
    closed: &WakeTask,
    space: Option<&str>,
) -> Result<(Vec<WakeTask>, Vec<String>), sqlx::Error> {
    let owner = if space.is_some() {
        "t.workspace_id = $1::uuid".to_owned()
    } else {
        format!("t.user_id = $1::uuid AND {PERSONAL}")
    };
    let scope_id = space.unwrap_or(&closed.user_id);
    let active = "t.status IN ('open', 'in_progress')";
    let query = |filter: String| {
        sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM tasks t WHERE {owner} AND {filter}"
        ))
    };

    let mut rows: Vec<WakeTask> = Vec::new();
    let dependents: Vec<WakeTask> = sqlx::query_as::<_, Row>(query(format!(
        "{active} AND t.blocked_by @> ARRAY[$2::uuid]"
    )))
    .bind(scope_id)
    .bind(&closed.id)
    .fetch_all(db)
    .await?
    .into_iter()
    .map(WakeTask::from)
    .collect();
    for row in dependents.iter().cloned() {
        put(&mut rows, row);
    }
    if let Some(parent) = &closed.parent_id {
        let family: Vec<WakeTask> = sqlx::query_as::<_, Row>(query(format!(
            "(t.id = $2::uuid OR (t.parent_id = $2::uuid AND {active}))"
        )))
        .bind(scope_id)
        .bind(parent)
        .fetch_all(db)
        .await?
        .into_iter()
        .map(WakeTask::from)
        .collect();
        for row in family {
            put(&mut rows, row);
        }
        let latest: Option<WakeTask> = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM tasks t WHERE {owner} AND t.parent_id = $2::uuid AND t.id <> $3::uuid
               AND t.status NOT IN ('open', 'in_progress')
             ORDER BY t.updated_at DESC, t.id DESC LIMIT 1"
        )))
        .bind(scope_id)
        .bind(parent)
        .bind(&closed.id)
        .fetch_optional(db)
        .await?
        .map(WakeTask::from);
        if let Some(row) = latest {
            put(&mut rows, row);
        }
    }
    let mut named: Vec<String> = Vec::new();
    for b in dependents.iter().flat_map(|d| &d.blocked_by) {
        if *b != closed.id && !named.contains(b) && !rows.iter().any(|r| r.id == *b) && is_uuid(b) {
            named.push(b.clone());
        }
    }
    let mut unknown = Vec::new();
    if !named.is_empty() {
        let found: Vec<WakeTask> = sqlx::query_as::<_, Row>(query("t.id = ANY($2::uuid[])".into()))
            .bind(scope_id)
            .bind(&named)
            .fetch_all(db)
            .await?
            .into_iter()
            .map(WakeTask::from)
            .collect();
        for row in found {
            put(&mut rows, row);
        }
        let missing: Vec<&String> = named
            .iter()
            .filter(|b| !rows.iter().any(|r| r.id == **b))
            .collect();
        if !missing.is_empty() {
            unknown = sqlx::query_scalar("SELECT id::text FROM tasks WHERE id = ANY($1::uuid[])")
                .bind(missing)
                .fetch_all(db)
                .await?;
        }
    }
    rows.retain(|r| r.id != closed.id);
    Ok((rows, unknown))
}

/// `recipientsOf`: a personal task's owner; in a space its author and a
/// user assignee, each only while a non-guest member of an active local
/// account. ponytail: federated (remote) members are not recipients until
/// federation is ported.
async fn recipients_of(db: &PgPool, task: &WakeTask) -> Result<Vec<String>, sqlx::Error> {
    let owner = task.user_id.clone();
    let Some(ws) = task.workspace_id.as_deref().filter(|w| is_uuid(w)) else {
        return Ok(vec![owner]);
    };
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM workspaces WHERE id = $1::uuid AND kind = 'shared')",
    )
    .bind(ws)
    .fetch_one(db)
    .await?;
    if !shared {
        return Ok(vec![owner]);
    }
    let mut candidates = vec![owner.clone()];
    if task.assignee_kind.as_deref() == Some("user")
        && let Some(r) = task
            .assignee_ref
            .as_ref()
            .filter(|r| !r.is_empty() && **r != owner)
    {
        candidates.push(r.clone());
    }
    let mut out = Vec::new();
    for user in candidates {
        if !is_uuid(&user) {
            continue;
        }
        let role: Option<String> = sqlx::query_scalar(
            "SELECT m.role::text FROM workspace_members m
               JOIN workspaces w ON w.id = m.workspace_id
               JOIN users u ON u.id = m.user_id
              WHERE m.workspace_id = $1::uuid AND m.user_id = $2::uuid AND w.kind = 'shared'
                AND u.is_active AND u.kind = 'local'
              LIMIT 1",
        )
        .bind(ws)
        .bind(&user)
        .fetch_optional(db)
        .await?;
        if role.is_some_and(|r| r != "guest") {
            out.push(user);
        }
    }
    Ok(out)
}

/// `notifyWoken`: one notification per woken task and recipient, combined
/// when one close woke a task both ways.
async fn notify_woken(
    db: &PgPool,
    closed: &WakeTask,
    cause: Cause,
    events: &[Event],
    woken: &[&WakeTask],
) -> Result<(), sqlx::Error> {
    let mut order: Vec<&str> = Vec::new();
    for e in events {
        if !order.contains(&e.task_id.as_str()) {
            order.push(&e.task_id);
        }
    }
    for task_id in order {
        let task_events: Vec<&Event> = events.iter().filter(|e| e.task_id == task_id).collect();
        let title = &task_events[0].title;
        let kinds: Vec<&str> = task_events.iter().map(|e| e.kind.name()).collect();
        let unblocked = kinds.contains(&"task.unblocked");
        let message = if unblocked && kinds.contains(&"task.children_completed") {
            format!("“{title}” is unblocked and all its sub-tasks are done")
        } else if unblocked {
            format!("“{title}” is unblocked")
        } else {
            format!("All sub-tasks of “{title}” are done")
        };
        let body = format!(
            "Triggered by {} “{}”.",
            if cause == Cause::Deleted {
                "deleting"
            } else {
                "closing"
            },
            closed.title
        );
        let metadata = json!({
            "taskId": task_id, "triggeredBy": closed.id, "workspaceId": closed.workspace_id,
            "wakeups": kinds, "cause": cause.name(),
        });
        // `notify` files under `metadata.workspaceId` when it is a uuid.
        let workspace = closed.workspace_id.as_deref().filter(|w| is_uuid(w));
        let Some(task) = woken.iter().find(|t| t.id == task_id) else {
            continue;
        };
        for recipient in recipients_of(db, task).await? {
            sqlx::query(
                "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
                 VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::jsonb) ON CONFLICT DO NOTHING",
            )
            .bind(&recipient)
            .bind(workspace)
            .bind(if unblocked {
                "task_unblocked"
            } else {
                "task_children_completed"
            })
            .bind(&message)
            .bind(&body)
            .bind(metadata.to_string())
            .execute(db)
            .await?;
        }
    }
    Ok(())
}

/// `markRoleHeartbeatDue`: the enabled heartbeat hook of the role a personal
/// task is assigned to, due now unless already due. Returns the marked ids.
///
/// # Errors
/// The database error.
pub async fn mark_role_heartbeat_due(
    db: &PgPool,
    user_id: &str,
    task_id: &str,
    now_ms: i64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE hooks SET next_run_at = timestamptz 'epoch' + $3::bigint * interval '1 millisecond', updated_at = timestamptz 'epoch' + $3::bigint * interval '1 millisecond'
          WHERE trigger = 'heartbeat' AND is_enabled AND user_id = $1::uuid
            AND trigger_config->>'role' = (SELECT t.assignee_ref FROM tasks t
                  WHERE t.id = $2::uuid AND t.user_id = $1::uuid AND t.assignee_kind = 'role' AND {PERSONAL})
            AND (next_run_at IS NULL OR next_run_at > timestamptz 'epoch' + $3::bigint * interval '1 millisecond')
         RETURNING id::text"
    )))
    .bind(user_id)
    .bind(task_id)
    .bind(now_ms)
    .fetch_all(db)
    .await
}

/// One event on the wire, Node's key order (`k u w t b c`).
fn wire(e: &Event) -> String {
    json!({
        "k": e.kind.wire(), "u": e.user_id, "w": e.workspace_id,
        "t": e.task_id, "b": e.triggered_by, "c": e.cause.name(),
    })
    .to_string()
}

/// `encodeWakeups`: `{"v":1,"o":…,"e":[…]}` payloads of at most `max_bytes`.
#[must_use]
pub fn encode_wakeups(origin: &str, events: &[Event], max_bytes: usize) -> Vec<String> {
    let prefix = format!("{{\"v\":1,\"o\":{},\"e\":[", Value::from(origin));
    let suffix = "]}";
    let frame = prefix.len() + suffix.len();
    let mut out = Vec::new();
    let mut batch: Vec<String> = Vec::new();
    let mut size = frame;
    for e in events {
        let item = wire(e);
        if frame + item.len() > max_bytes {
            tracing::warn!(
                task_id = e.task_id,
                "Task wakeup too large for NOTIFY; not sent to other processes"
            );
            continue;
        }
        let comma = usize::from(!batch.is_empty());
        if size + item.len() + comma > max_bytes {
            out.push(format!("{prefix}{}{suffix}", batch.join(",")));
            batch.clear();
            size = frame;
        }
        size += item.len() + usize::from(!batch.is_empty());
        batch.push(item);
    }
    if !batch.is_empty() {
        out.push(format!("{prefix}{}{suffix}", batch.join(",")));
    }
    out
}

/// A relayed event: `(user, woken task)`, all the listener needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub user_id: String,
    pub task_id: String,
}

/// `decodeWakeups` on the parsed payload: `(origin, valid events)`, `None`
/// when it is not one of ours. Events with a bad kind, cause or id are dropped.
#[must_use]
pub fn decode_wakeups(payload: &Value) -> Option<(String, Vec<Remote>)> {
    let origin = payload.get("o")?.as_str()?;
    let utf16 = origin.encode_utf16().count();
    if payload.get("v") != Some(&json!(1)) || utf16 == 0 || utf16 > 200 {
        return None;
    }
    let uuid = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .filter(|s| is_uuid(s))
            .map(str::to_owned)
    };
    let events = payload
        .get("e")?
        .as_array()?
        .iter()
        .filter_map(|e| {
            let kind = e.get("k").and_then(Value::as_str)?;
            let cause = e.get("c").and_then(Value::as_str)?;
            let (user, task) = (uuid(e.get("u"))?, uuid(e.get("t"))?);
            uuid(e.get("b"))?;
            let ws_ok = match e.get("w") {
                Some(Value::Null) => true,
                w => uuid(w).is_some(),
            };
            (matches!(kind, "u" | "c") && matches!(cause, "closed" | "deleted") && ws_ok).then_some(
                Remote {
                    user_id: user,
                    task_id: task,
                },
            )
        })
        .collect();
    Some((origin.to_owned(), events))
}

/// `dispatchWakeups` for a close or delete written by this process: compute,
/// notify, mark role heartbeats, then relay to the other processes. `closed`
/// carries its new status (for a delete: the deleted row with the delete time
/// as `updated_at_ms`; its status is read as `deleted`). `space` is the
/// shared workspace the task lives in, if any.
///
/// # Errors
/// The first database error; the relay is still attempted after a failed
/// notification, as in Node's `finally`.
pub async fn dispatch(
    db: &PgPool,
    closed: &WakeTask,
    previous_status: &str,
    cause: Cause,
    space: Option<&str>,
) -> Result<Vec<Event>, sqlx::Error> {
    if !is_active(previous_status) {
        return Ok(Vec::new());
    }
    let mut subject = closed.clone();
    if cause == Cause::Deleted {
        subject.status = "deleted".into();
    }
    let (rows, unknown) = wakeup_context(db, &subject, space).await?;
    let (unblocked, parent) = compute_wakeups(&subject, previous_status, &rows, &unknown);
    let event = |kind, t: &WakeTask| Event {
        kind,
        user_id: t.user_id.clone(),
        workspace_id: closed.workspace_id.clone(),
        task_id: t.id.clone(),
        title: t.title.clone(),
        triggered_by: closed.id.clone(),
        cause,
    };
    let mut events: Vec<Event> = unblocked
        .iter()
        .map(|t| event(Kind::Unblocked, t))
        .collect();
    let mut woken = unblocked.clone();
    if let Some(p) = parent {
        events.push(event(Kind::ChildrenCompleted, p));
        woken.push(p);
    }
    // The local listener of Node's role heartbeats (`onRoleTaskWakeup`).
    let now = octipus_db::queue::now_ms();
    for e in &events {
        match mark_role_heartbeat_due(db, &e.user_id, &e.task_id, now).await {
            Ok(marked) if !marked.is_empty() => {
                tracing::info!(task_id = e.task_id, hook_ids = ?marked, "Role heartbeat marked due by a task wakeup");
            }
            Ok(_) => {}
            Err(err) => tracing::error!(%err, task_id = e.task_id, "Task wakeup listener failed"),
        }
    }
    let notified = notify_woken(db, closed, cause, &events, &woken).await;
    for payload in encode_wakeups(process_origin(), &events, MAX_PAYLOAD_BYTES) {
        if let Err(err) = sqlx::query("SELECT pg_notify($1, $2)")
            .bind(TASK_WAKEUP_CHANNEL)
            .bind(payload)
            .execute(db)
            .await
        {
            tracing::warn!(%err, triggered_by = closed.id, "Task wakeup publish to other processes failed");
        }
    }
    notified.map(|()| events)
}

/// Handle one relayed payload: skip this process's own, mark the role
/// heartbeats of the rest. Returns the marked hook ids.
///
/// # Errors
/// The database error.
pub async fn receive(
    db: &PgPool,
    origin: &str,
    payload: &Value,
) -> Result<Vec<String>, sqlx::Error> {
    let Some((from, events)) = decode_wakeups(payload) else {
        tracing::warn!(payload = %payload.to_string().chars().take(200).collect::<String>(), "Task wakeup bridge: dropped malformed payload");
        return Ok(Vec::new());
    };
    if from == origin {
        return Ok(Vec::new());
    }
    let mut marked = Vec::new();
    let mut seen = HashSet::new();
    let now = octipus_db::queue::now_ms();
    for e in events {
        if !seen.insert((e.user_id.clone(), e.task_id.clone())) {
            continue;
        }
        let ids = mark_role_heartbeat_due(db, &e.user_id, &e.task_id, now).await?;
        if !ids.is_empty() {
            tracing::info!(task_id = e.task_id, hook_ids = ?ids, "Role heartbeat marked due by a relayed task wakeup");
        }
        marked.extend(ids);
    }
    Ok(marked)
}

/// LISTEN on [`TASK_WAKEUP_CHANNEL`] until aborted, handing each payload to
/// [`receive`]. A failing LISTEN is retried with backoff (5 s doubling to
/// 5 min). Run only in the process that owns the role heartbeats.
pub async fn run_listener(db: PgPool) {
    let origin = process_origin();
    let mut delay = LISTEN_RETRY_INITIAL;
    loop {
        let mut sub = match Subscriber::connect(&db).await {
            Ok(mut s) => match s.subscribe(TASK_WAKEUP_CHANNEL).await {
                Ok(()) => s,
                Err(err) => {
                    tracing::warn!(%err, retry_in_s = delay.as_secs(), "Task wakeup bridge: LISTEN failed; retrying");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(LISTEN_RETRY_MAX);
                    continue;
                }
            },
            Err(err) => {
                tracing::warn!(%err, retry_in_s = delay.as_secs(), "Task wakeup bridge: LISTEN failed; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(LISTEN_RETRY_MAX);
                continue;
            }
        };
        delay = LISTEN_RETRY_INITIAL;
        tracing::info!(
            channel = TASK_WAKEUP_CHANNEL,
            "Task wakeup bridge listening"
        );
        loop {
            match sub.try_recv().await {
                Ok(Some((_, payload))) => {
                    if let Err(err) = receive(&db, origin, &payload).await {
                        tracing::error!(%err, "Task wakeup bridge: receive failed");
                    }
                }
                // Reconnected: wakeups sent meanwhile are lost (a shortcut only).
                Ok(None) => tracing::warn!("Task wakeup bridge: connection lost; listening again"),
                Err(err) => {
                    tracing::warn!(%err, "Task wakeup bridge: listener failed; reconnecting");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str, status: &str, parent: Option<&str>, blocked_by: &[&str], at: i64) -> WakeTask {
        WakeTask {
            id: id.into(),
            user_id: "u".into(),
            workspace_id: None,
            title: id.into(),
            status: status.into(),
            parent_id: parent.map(Into::into),
            blocked_by: blocked_by.iter().map(|s| (*s).into()).collect(),
            updated_at_ms: Some(at),
            assignee_kind: None,
            assignee_ref: None,
        }
    }

    fn ids(v: &[&WakeTask]) -> Vec<String> {
        v.iter().map(|t| t.id.clone()).collect()
    }

    #[test]
    fn last_blocker_wakes_and_only_the_latest_close_fires() {
        let closed = t("b1", "done", None, &[], 10);
        let other_open = [
            t("x", "open", None, &["b1", "b2"], 0),
            t("b2", "open", None, &[], 0),
        ];
        assert!(
            compute_wakeups(&closed, "open", &other_open, &[])
                .0
                .is_empty()
        );
        // b2 closed later than b1: b1's close is not the one that fires.
        let later = [
            t("x", "open", None, &["b1", "b2"], 0),
            t("b2", "done", None, &[], 11),
        ];
        assert!(compute_wakeups(&closed, "open", &later, &[]).0.is_empty());
        let earlier = [
            t("x", "open", None, &["b1", "b2"], 0),
            t("b2", "done", None, &[], 9),
        ];
        assert_eq!(
            ids(&compute_wakeups(&closed, "open", &earlier, &[]).0),
            ["x"]
        );
        // Same millisecond: the larger id is later.
        let tie = [
            t("x", "open", None, &["b1", "b0"], 0),
            t("b0", "done", None, &[], 10),
        ];
        assert_eq!(ids(&compute_wakeups(&closed, "open", &tie, &[]).0), ["x"]);
        // An unreadable blocker blocks; a re-close wakes nobody.
        let unknown = [t("x", "open", None, &["b1", "zz"], 0)];
        assert!(
            compute_wakeups(&closed, "open", &unknown, &["zz".into()])
                .0
                .is_empty()
        );
        assert!(compute_wakeups(&closed, "done", &earlier, &[]).0.is_empty());
    }

    #[test]
    fn last_child_completes_an_active_parent() {
        let closed = t("c1", "done", Some("p"), &[], 10);
        let open_sibling = [
            t("p", "open", None, &[], 0),
            t("c2", "open", Some("p"), &[], 0),
        ];
        assert!(
            compute_wakeups(&closed, "in_progress", &open_sibling, &[])
                .1
                .is_none()
        );
        let done = [
            t("p", "open", None, &[], 0),
            t("c2", "done", Some("p"), &[], 3),
        ];
        assert_eq!(
            compute_wakeups(&closed, "in_progress", &done, &[])
                .1
                .map(|p| p.id.as_str()),
            Some("p")
        );
        let closed_parent = [t("p", "done", None, &[], 0)];
        assert!(
            compute_wakeups(&closed, "open", &closed_parent, &[])
                .1
                .is_none()
        );
    }

    fn ev(n: usize) -> Event {
        Event {
            kind: if n.is_multiple_of(2) {
                Kind::Unblocked
            } else {
                Kind::ChildrenCompleted
            },
            user_id: "00000000-0000-4000-8000-000000000001".into(),
            workspace_id: None,
            task_id: format!("00000000-0000-4000-8000-{n:012}"),
            title: "t".into(),
            triggered_by: "00000000-0000-4000-8000-000000000002".into(),
            cause: Cause::Closed,
        }
    }

    #[test]
    fn payloads_split_under_the_limit_and_round_trip() {
        let events: Vec<Event> = (0..60).map(ev).collect();
        let payloads = encode_wakeups("o", &events, MAX_PAYLOAD_BYTES);
        assert!(payloads.len() > 1);
        let mut back = Vec::new();
        for p in &payloads {
            assert!(p.len() <= MAX_PAYLOAD_BYTES);
            let (origin, evs) = decode_wakeups(&serde_json::from_str(p).unwrap()).unwrap();
            assert_eq!(origin, "o");
            back.extend(evs.into_iter().map(|r| r.task_id));
        }
        assert_eq!(
            back,
            events.iter().map(|e| e.task_id.clone()).collect::<Vec<_>>()
        );
        assert!(payloads[0].starts_with(r#"{"v":1,"o":"o","e":[{"k":"u","u":"#));
    }

    #[test]
    fn decode_drops_foreign_and_malformed_events() {
        assert!(decode_wakeups(&json!({"v": 2, "o": "x", "e": []})).is_none());
        assert!(decode_wakeups(&json!({"v": 1, "o": "", "e": []})).is_none());
        assert!(decode_wakeups(&json!("text")).is_none());
        let good = serde_json::from_str::<Value>(&wire(&ev(0))).unwrap();
        let mut bad_kind = good.clone();
        bad_kind["k"] = json!("x");
        let mut bad_ws = good.clone();
        bad_ws["w"] = json!("nope");
        let (_, evs) =
            decode_wakeups(&json!({"v": 1, "o": "x", "e": [good, bad_kind, bad_ws, null]}))
                .unwrap();
        assert_eq!(evs.len(), 1);
    }

    #[test]
    fn payload_limit_counts_utf8_bytes_and_accepts_exact_fit() {
        let event = ev(0);
        let origin = "peer-🦞\"\\";
        let encoded = encode_wakeups(origin, std::slice::from_ref(&event), usize::MAX);
        let bytes = encoded[0].len();
        assert_eq!(
            encode_wakeups(origin, std::slice::from_ref(&event), bytes),
            encoded
        );
        assert!(encode_wakeups(origin, std::slice::from_ref(&event), bytes - 1).is_empty());
        assert!(encode_wakeups(origin, &[], 0).is_empty());
        let pair = encode_wakeups(origin, &[event.clone(), event], bytes);
        assert_eq!(pair, vec![encoded[0].clone(), encoded[0].clone()]);
        for frame in pair {
            let (decoded_origin, events) =
                decode_wakeups(&serde_json::from_str(&frame).unwrap()).unwrap();
            assert_eq!(decoded_origin, origin);
            assert_eq!(events.len(), 1);
        }
    }

    #[test]
    fn origin_limit_uses_js_utf16_and_invalid_ids_fail_closed() {
        let wire: Value = serde_json::from_str(&wire(&ev(0))).unwrap();
        for origin in ["x".repeat(200), "🦞".repeat(100)] {
            assert!(decode_wakeups(&json!({"v": 1, "o": origin, "e": [wire.clone()]})).is_some());
        }
        for origin in ["x".repeat(201), "🦞".repeat(101)] {
            assert!(decode_wakeups(&json!({"v": 1, "o": origin, "e": [wire.clone()]})).is_none());
        }
        for key in ["u", "t", "b", "w", "k", "c"] {
            for invalid in [Value::Null, json!(17), json!("invalid"), json!({})] {
                if key == "w" && invalid.is_null() {
                    continue; // Personal workspace is explicitly null.
                }
                let mut bad = wire.clone();
                bad[key] = invalid;
                let (_, decoded) =
                    decode_wakeups(&json!({"v": 1, "o": "peer", "e": [bad, wire.clone()]}))
                        .unwrap();
                assert_eq!(
                    decoded.len(),
                    1,
                    "invalid {key} must not discard valid sibling"
                );
            }
            let mut missing = wire.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                decode_wakeups(&json!({"v": 1, "o": "peer", "e": [missing]}))
                    .unwrap()
                    .1
                    .is_empty()
            );
        }
    }
}
