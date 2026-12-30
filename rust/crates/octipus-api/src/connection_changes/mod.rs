//! Changes that agents propose for the outside systems of a shared space
//! ([`crate::space_bridge`]). An agent files the complete calls ([`filing`]);
//! an owner or editor approves exactly those; then the server makes them
//! ([`runner`]), without any model.
//!
//! What was filed never changes: triggers refuse it, and the digest an
//! approver sends must be that of what is stored. Whatever a change was
//! prepared for is looked at again when it is approved and before every call
//! ([`obstacle`]).
//!
//! Locks are taken in this order: space, connection, change.

pub(crate) mod filing;
pub(crate) mod runner;

use octipus_tools::ToolContext;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use crate::AppState;
use crate::protection_policy::MODULE;
use crate::routes::spaces::{Out, display_names, refuse};
use crate::space_bridge::{self, Mode, Release};

/// Whether a change was approved too long ago to start or go on, by the clock
/// of the database: also after a restart, or in a backup that was put back.
const LATE: &str =
    "(decided_at IS NOT NULL AND decided_at <= clock_timestamp() - interval '60 minutes')";
const TOO_LATE: &str = "More than an hour had passed since it was approved.";

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct Change {
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    pub(crate) number: i32,
    pub(crate) connection_id: String,
    pub(crate) connection_name: String,
    pub(crate) endpoint_revision: i32,
    /// Of what is in it: that of the conversation it was prepared in and that
    /// of the connection, whichever is higher.
    pub(crate) protection_level: i16,
    pub(crate) requester_id: Option<String>,
    pub(crate) session_id: String,
    pub(crate) reason: String,
    pub(crate) replaces: Option<i32>,
    pub(crate) digest: String,
    pub(crate) expires_at: String,
    pub(crate) created_at: String,
    /// `waiting`, `approved`, `running`, `done`, `failed`, `unclear`,
    /// `stopped`, `rejected`, `returned`, `withdrawn` or `expired`.
    pub(crate) state: String,
    pub(crate) state_reason: Option<String>,
    pub(crate) decided_by: Option<String>,
    pub(crate) decided_at: Option<String>,
    pub(crate) comment: Option<String>,
    pub(crate) finished_at: Option<String>,
    pub(crate) resolved_by: Option<String>,
    pub(crate) resolved_at: Option<String>,
    pub(crate) happened: Option<bool>,
    pub(crate) resolution_note: Option<String>,
    /// `expires_at` has passed.
    pub(crate) expired: bool,
    /// It was approved too long ago ([`LATE`]).
    pub(crate) late: bool,
    /// How many of its calls are done, and how many it has.
    pub(crate) made: i32,
    pub(crate) planned: i32,
}

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct Call {
    pub(crate) seq: i32,
    pub(crate) tool: String,
    pub(crate) tool_hash: String,
    /// [`canonical`]: these are sent.
    pub(crate) arguments: String,
    pub(crate) check_tool: Option<String>,
    pub(crate) check_hash: Option<String>,
    pub(crate) check_arguments: Option<String>,
    pub(crate) before_text: Option<String>,
    pub(crate) before_hash: Option<String>,
    /// `pending`, `started`, `done`, `failed` or `unclear`.
    pub(crate) state: String,
    pub(crate) result: Option<String>,
    /// The protection level of `result`: the connection's during the call.
    pub(crate) answer_level: Option<i16>,
    pub(crate) started_at: Option<String>,
    pub(crate) finished_at: Option<String>,
}

/// JSON text with sorted keys: one text for the same arguments. What is
/// stored, shown and compared is made from it.
pub(crate) fn canonical(v: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                let sorted = keys.into_iter().map(|k| (k.clone(), sorted(&o[k])));
                Value::Object(sorted.collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(v).to_string()
}

/// SHA-256 of everything an approver decides about. The change's id is part
/// of it, so an approval counts for one change only.
pub(crate) fn digest(change: &Change, calls: &[Call]) -> String {
    let calls: Vec<Value> = calls
        .iter()
        .map(|c| {
            json!([
                c.seq,
                c.tool,
                c.tool_hash,
                c.arguments,
                c.check_tool,
                c.check_hash,
                c.check_arguments,
                c.before_text,
                c.before_hash
            ])
        })
        .collect();
    let content = json!({
        "id": change.id, "space": change.workspace_id, "number": change.number,
        "connection": change.connection_id, "connectionName": change.connection_name,
        "endpoint": change.endpoint_revision, "level": change.protection_level,
        "requester": change.requester_id, "session": change.session_id,
        "reason": change.reason, "replaces": change.replaces, "calls": calls,
    });
    let content = content.as_object().cloned().unwrap_or_default();
    octipus_tools::recovery::argument_hash(&content)
}

/// SHA-256 of what a server answered about an entry, with its numbers as they
/// are: two that JavaScript cannot tell apart are two entries.
pub(crate) fn answer_hash(answer: &Value) -> String {
    octipus_security::crypto::sha256_hex(canonical(answer).as_bytes())
}

// ── reading ──────────────────────────────────────────────────────────────

/// Changes `filter` finds; it can use `$1` and `$2`, and end with an order
/// and a lock. An `OR` needs its own parentheses.
pub(crate) async fn select<'e>(
    db: impl sqlx::PgExecutor<'e>,
    filter: &str,
    binds: (&str, &str),
) -> Result<Vec<Change>, sqlx::Error> {
    let iso = crate::routes::spaces::iso;
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT id::text, workspace_id::text, number, connection_id::text, connection_name, endpoint_revision,
                protection_level, requester_id::text, session_id::text, reason, replaces, digest,
                {} AS expires_at, {} AS created_at, state, state_reason, decided_by::text,
                {} AS decided_at, comment, {} AS finished_at, resolved_by::text,
                {} AS resolved_at, happened, resolution_note, expires_at <= now() AS expired,
                {LATE} AS late, {MADE} AS made, {PLANNED} AS planned
           FROM space_changes WHERE ($1::text || $2::text) IS NOT NULL AND {filter}",
        iso("expires_at"),
        iso("created_at"),
        iso("decided_at"),
        iso("finished_at"),
        iso("resolved_at"),
    )))
    .bind(binds.0)
    .bind(binds.1)
    .fetch_all(db)
    .await
}

pub(crate) async fn calls<'e>(
    db: impl sqlx::PgExecutor<'e>,
    change: &str,
) -> Result<Vec<Call>, sqlx::Error> {
    let iso = crate::routes::spaces::iso;
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT seq, tool, tool_hash, arguments, check_tool, check_hash, check_arguments, before_text, before_hash,
                state, result, answer_level, {} AS started_at, {} AS finished_at
           FROM space_change_calls WHERE change_id = $1::uuid ORDER BY seq",
        iso("started_at"),
        iso("finished_at"),
    )))
    .bind(change)
    .fetch_all(db)
    .await
}

const MADE: &str = "(SELECT count(*)::int FROM space_change_calls k WHERE k.change_id = space_changes.id AND k.state = 'done')";
const PLANNED: &str =
    "(SELECT count(*)::int FROM space_change_calls k WHERE k.change_id = space_changes.id)";

/// " after 1 of 2 calls" for a change whose row the caller has locked, if some
/// of its calls are done. Read by itself: what [`select`] counted while it
/// waited for the lock can be old.
async fn progress(c: &mut PgConnection, id: &str) -> Result<String, sqlx::Error> {
    let (made, planned): (i32, i32) = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {MADE}, {PLANNED} FROM space_changes WHERE id = $1::uuid"
    )))
    .bind(id)
    .fetch_one(c)
    .await?;
    Ok(after(made, planned))
}

fn after(made: i32, planned: i32) -> String {
    if made == 0 {
        return String::new();
    }
    format!(" after {made} of {planned} calls")
}

/// The change `id` with its row locked, after its connection's.
async fn locked(c: &mut PgConnection, id: &str) -> Result<Option<Change>, sqlx::Error> {
    sqlx::query(
        "SELECT 1 FROM space_connections WHERE id = (SELECT connection_id FROM space_changes WHERE id = $1::uuid) FOR SHARE",
    )
    .bind(id)
    .execute(&mut *c)
    .await?;
    let found = select(&mut *c, "id = $1::uuid FOR UPDATE", (id, "")).await?;
    Ok(found.into_iter().next())
}

/// The role of an account that may act now in the space.
async fn role(c: &mut PgConnection, ws: &str, user: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT m.role FROM workspace_members m JOIN users u ON u.id = m.user_id
          WHERE m.workspace_id = $1::uuid AND u.id = $2::uuid AND u.is_active AND u.kind = 'local'",
    )
    .bind(ws)
    .bind(user)
    .fetch_optional(c)
    .await
}

pub(crate) fn may_propose(role: &str) -> bool {
    matches!(role, "owner" | "editor" | "commenter")
}

pub(crate) fn may_decide(role: &str) -> bool {
    matches!(role, "owner" | "editor")
}

/// The arguments of the entry check of `release` for a call with `arguments`:
/// the owner chose which argument of the call has the value of each.
fn check_arguments(release: &Release, arguments: &Value) -> Result<Option<String>, String> {
    let Some(map) = &release.check_arguments else {
        return Ok(None);
    };
    let map: Map<String, Value> = serde_json::from_str(map).map_err(|e| e.to_string())?;
    let mut out = Map::new();
    for (name, from) in map {
        let from = from.as_str().unwrap_or_default();
        match arguments.get(from) {
            Some(v) if !v.is_null() => out.insert(name, v.clone()),
            _ => {
                return Err(format!(
                    "\"{}\" needs the argument \"{from}\": it says which entry is changed.",
                    release.name
                ));
            }
        };
    }
    Ok(Some(canonical(&Value::Object(out))))
}

/// Whether protection levels count now; if that is not known, they do.
pub(crate) async fn protection_on(state: &AppState) -> bool {
    let settings = match state.native.as_ref() {
        Some(native) => native.settings().current().await,
        None => None,
    };
    settings.is_none_or(|s| s.modules_enabled.iter().any(|m| m == MODULE))
}

/// Why the change can no longer be done as it was filed; `None` if it can.
/// With the row of the connection locked the answer holds until the end of
/// the transaction, except for the release of a tool. `protection` is
/// [`protection_on`].
pub(crate) async fn obstacle(
    c: &mut PgConnection,
    protection: bool,
    change: &Change,
    calls: &[Call],
) -> Result<Option<String>, sqlx::Error> {
    let name = &change.connection_name;
    let no = |why: String| Ok(Some(why));
    let requester = match &change.requester_id {
        Some(id) => role(&mut *c, &change.workspace_id, id).await?,
        None => None,
    };
    if !requester.is_some_and(|r| may_propose(&r)) {
        return no("Whoever proposed it may no longer use agents in this space.".to_owned());
    }
    if digest(change, calls) != change.digest {
        return no("What is stored is not what was proposed.".to_owned());
    }
    let row = space_bridge::row(&mut *c, &change.connection_id).await?;
    let Some(row) = row else {
        return no(format!("The connection \"{name}\" was removed."));
    };
    if row.state == "archived" {
        return no("This space is archived.".to_owned());
    }
    if row.endpoint_revision != change.endpoint_revision {
        return no(format!(
            "The connection \"{name}\" was set up again after this was proposed."
        ));
    }
    if protection && row.protection_level < change.protection_level {
        return no(format!(
            "This change has protection level {}, and the connection \"{name}\" is set to level {}.",
            change.protection_level, row.protection_level
        ));
    }
    let releases = space_bridge::releases(&mut *c, &change.connection_id).await?;
    let find = |tool: &str, mode| releases.iter().find(|r| r.name == tool && r.is(mode));
    for call in calls.iter().filter(|c| c.state == "pending") {
        let Some(release) = find(&call.tool, Mode::Propose) else {
            return no(format!(
                "The tool \"{}\" is no longer released for proposing changes.",
                call.tool
            ));
        };
        let arguments = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        let check_hash = release
            .check_tool
            .as_ref()
            .and_then(|t| find(t, Mode::Read))
            .map(|r| &r.hash);
        if release.hash != call.tool_hash
            || release.check_tool != call.check_tool
            || check_hash != call.check_hash.as_ref()
            || check_arguments(release, &arguments).ok().flatten() != call.check_arguments
        {
            return no(format!(
                "The tool \"{}\" or its check was released again after this was proposed.",
                call.tool
            ));
        }
    }
    Ok(None)
}

// ── the end of a change ──────────────────────────────────────────────────

/// Ends a change whose row the caller has locked, and tells whom it concerns.
async fn settle(
    c: &mut PgConnection,
    change: &Change,
    state: &str,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE space_changes SET state = $2, state_reason = $3, finished_at = now(), lease = NULL,
           lease_until = NULL, told_at = CASE WHEN $2 = 'withdrawn' THEN now() END WHERE id = $1::uuid",
    )
    .bind(&change.id)
    .bind(state)
    .bind(reason)
    .execute(&mut *c)
    .await?;
    let n = change.number;
    let name = &change.connection_name;
    let after = progress(c, &change.id).await?;
    let title = match state {
        "done" => format!("Change #{n} is done"),
        "failed" => format!("Change #{n} failed{after}"),
        "unclear" if after.is_empty() => format!("Change #{n}: unclear whether it was done"),
        "unclear" => format!("Change #{n}: unclear{after}"),
        "stopped" if after.is_empty() => format!("Change #{n} was stopped, nothing was done"),
        "stopped" => format!("Change #{n} was stopped{after}"),
        "rejected" => format!("Change #{n} was rejected"),
        "returned" => format!("Change #{n} was returned with a comment"),
        "expired" => format!("Change #{n} expired without an answer"),
        _ => return Ok(()),
    };
    let requester = change.requester_id.as_deref().unwrap_or_default();
    let everyone = state == "unclear";
    let body = if everyone {
        format!(
            "Somebody has to look in \"{name}\" and note what happened. Until then no other change runs there."
        )
    } else {
        format!("In \"{name}\".")
    };
    tell(
        c,
        change,
        &format!("space_change_{state}"),
        (&title, &body),
        |user, role| user == requester || (everyone && may_decide(role)),
    )
    .await
}

/// A notification for the members `whom` picks (account, role). Its text has
/// nothing that an agent wrote.
async fn tell(
    c: &mut PgConnection,
    change: &Change,
    kind: &str,
    (title, body): (&str, &str),
    whom: impl Fn(&str, &str) -> bool,
) -> Result<(), sqlx::Error> {
    let members: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.user_id::text, m.role FROM workspace_members m JOIN users u ON u.id = m.user_id
          WHERE m.workspace_id = $1::uuid AND m.role <> 'guest' AND u.is_active AND u.kind = 'local'",
    )
    .bind(&change.workspace_id)
    .fetch_all(&mut *c)
    .await?;
    let users: Vec<String> = members
        .into_iter()
        .filter(|(user, role)| whom(user, role))
        .map(|(user, _)| user)
        .collect();
    let metadata = json!({ "spaceId": change.workspace_id, "connectionChangeId": change.id, "number": change.number });
    sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         SELECT u::uuid, $2::uuid, $3, $4, $5, $6::jsonb FROM unnest($1::text[]) u",
    )
    .bind(users)
    .bind(&change.workspace_id)
    .bind(kind)
    .bind(title)
    .bind(body)
    .bind(metadata.to_string())
    .execute(c)
    .await?;
    Ok(())
}

/// Stops what waits or is approved for a connection (or, with the id of a
/// space, for all of its connections). One that runs stops before its next
/// call ([`obstacle`]).
pub(crate) async fn stop_open(
    c: &mut PgConnection,
    column: &'static str,
    id: &str,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let filter = format!(
        "{column} = $1::uuid AND state IN ('waiting', 'approved') ORDER BY number FOR UPDATE"
    );
    for change in select(&mut *c, &filter, (id, "")).await? {
        settle(&mut *c, &change, "stopped", Some(reason)).await?;
    }
    Ok(())
}

// ── decisions of a person ────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Approve,
    Return,
    Reject,
}

async fn open(c: &mut PgConnection, ws: &str, id: &str) -> Out<Change> {
    match locked(c, id).await? {
        Some(change) if change.workspace_id.eq_ignore_ascii_case(ws) => Ok(change),
        _ => refuse("not_found", "Change not found"),
    }
}

/// Decides about a waiting change; the caller has checked that `user` is
/// signed in, in person. The first one counts.
pub(crate) async fn decide(
    db: &PgPool,
    protection: bool,
    user: &str,
    (ws, id): (&str, &str),
    decision: Decision,
    seen: &str,
    comment: Option<&str>,
) -> Out<Change> {
    let mut tx = db.begin().await?;
    let change = open(&mut tx, ws, id).await?;
    // Again, now that nothing else can happen to it.
    if !role(&mut tx, ws, user)
        .await?
        .is_some_and(|r| may_decide(&r))
    {
        return refuse(
            "forbidden_role",
            "Only owners and editors decide about a change",
        );
    }
    if change.state != "waiting" {
        let who = change.decided_by.clone().into_iter().collect::<Vec<_>>();
        let who = display_names(&mut tx, &who).await?.pop();
        let by = who
            .map(|(_, name)| format!(" by {name}"))
            .unwrap_or_default();
        return refuse(
            "already_decided",
            format!(
                "This change is no longer waiting: it is {}{by}.",
                word(&change.state)
            ),
        );
    }
    if seen != change.digest {
        return refuse(
            "other_content",
            "This is not the change that you were shown. Open it again.",
        );
    }
    if change.expired {
        settle(&mut tx, &change, "expired", None).await?;
        tx.commit().await?;
        return refuse("expired", "This change waited too long and has expired.");
    }
    if decision == Decision::Approve {
        let calls = calls(&mut *tx, id).await?;
        if let Some(why) = obstacle(&mut tx, protection, &change, &calls).await? {
            settle(&mut tx, &change, "stopped", Some(&why)).await?;
            tx.commit().await?;
            return refuse("cannot_run", format!("This change was stopped. {why}"));
        }
    }
    sqlx::query(
        "UPDATE space_changes SET decided_by = $2::uuid, decided_at = now(), comment = $3,
           state = CASE WHEN $4 THEN 'approved' ELSE state END WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(user)
    .bind(comment)
    .bind(decision == Decision::Approve)
    .execute(&mut *tx)
    .await?;
    let done = match decision {
        Decision::Approve => "change approved",
        Decision::Return => {
            settle(&mut tx, &change, "returned", None).await?;
            "change returned"
        }
        Decision::Reject => {
            settle(&mut tx, &change, "rejected", None).await?;
            "change rejected"
        }
    };
    audit(&mut tx, user, &change, done).await?;
    tx.commit().await?;
    Ok(change)
}

/// Takes back a waiting change (its requester), or stops an approved one that
/// does not run now (its requester, an owner or an editor).
pub(crate) async fn withdraw(db: &PgPool, user: &str, (ws, id): (&str, &str)) -> Out<()> {
    let mut tx = db.begin().await?;
    let change = open(&mut tx, ws, id).await?;
    let own = change.requester_id.as_deref() == Some(user);
    let role = role(&mut tx, ws, user).await?.unwrap_or_default();
    let (state, reason) = match change.state.as_str() {
        "waiting" if own => ("withdrawn", None),
        "approved" if own || may_decide(&role) => {
            let name = display_names(&mut tx, &[user.to_owned()]).await?.pop();
            let name = name.map_or_else(|| "a member".to_owned(), |(_, name)| name);
            let after = progress(&mut tx, &change.id).await?;
            let when = if after.is_empty() {
                " before it started"
            } else {
                &after
            };
            ("stopped", Some(format!("Stopped by {name}{when}.")))
        }
        "waiting" => {
            return refuse(
                "forbidden_role",
                "Only whoever proposed a change withdraws it",
            );
        }
        "approved" => {
            return refuse(
                "forbidden_role",
                "Only owners, editors and whoever proposed it stop a change",
            );
        }
        other => {
            return refuse(
                "already_decided",
                format!(
                    "This change can no longer be withdrawn: it is {}.",
                    word(other)
                ),
            );
        }
    };
    settle(&mut tx, &change, state, reason.as_deref()).await?;
    audit(
        &mut tx,
        user,
        &change,
        if state == "withdrawn" {
            "change withdrawn"
        } else {
            "change stopped"
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Notes what a person found out about an unclear change. Nothing is sent
/// again; the next change of the connection can run.
pub(crate) async fn resolve(
    db: &PgPool,
    user: &str,
    (ws, id): (&str, &str),
    happened: bool,
    note: &str,
) -> Out<Change> {
    let mut tx = db.begin().await?;
    let change = open(&mut tx, ws, id).await?;
    if !role(&mut tx, ws, user)
        .await?
        .is_some_and(|r| may_decide(&r))
    {
        return refuse(
            "forbidden_role",
            "Only owners and editors note what happened",
        );
    }
    if change.state != "unclear" || change.resolved_at.is_some() {
        return refuse(
            "already_decided",
            "There is nothing to clear up about this change",
        );
    }
    sqlx::query(
        "UPDATE space_changes SET resolved_by = $2::uuid, resolved_at = now(), happened = $3,
           resolution_note = $4, told_at = NULL WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(user)
    .bind(happened)
    .bind(note)
    .execute(&mut *tx)
    .await?;
    let requester = change.requester_id.as_deref();
    if requester != Some(user) {
        let was = if happened { "was" } else { "was not" };
        tell(
            &mut tx,
            &change,
            "space_change_cleared_up",
            (
                &format!("Change #{} {was} done", change.number),
                &format!(
                    "Somebody looked in \"{}\" and noted it. The page Changes has the note.",
                    change.connection_name
                ),
            ),
            |member, _| Some(member) == requester,
        )
        .await?;
    }
    audit(&mut tx, user, &change, "change cleared up").await?;
    tx.commit().await?;
    Ok(change)
}

async fn audit(c: &mut PgConnection, user: &str, change: &Change, done: &str) -> Out<()> {
    crate::routes::spaces::audit(
        c,
        user,
        "space_updated",
        &change.workspace_id,
        Some(("space_change", &change.id)),
        json!({ "connection": change.connection_name, "change": done, "number": change.number }),
    )
    .await
}

/// How a change ended, for the agent that proposed it: what was made stays
/// made, also if the rest was not.
fn ending(state: &str, made: i32, planned: i32) -> String {
    match state {
        "stopped" if made == 0 => "stopped, nothing was done".to_owned(),
        "stopped" | "failed" | "unclear" => format!("{state}{}", after(made, planned)),
        _ => word(state).to_owned(),
    }
}

/// A state as a sentence has it.
fn word(state: &str) -> &str {
    match state {
        "unclear" => "unclear, somebody has to look",
        "returned" => "returned with a comment",
        other => other,
    }
}

// ── the requester's next turn ────────────────────────────────────────────

/// What a turn tells the requester's agent. It counts as told once the turn
/// has ended with its answer ([`News::told`]); a turn that fails leaves it for the next.
#[derive(Default)]
pub(crate) struct News {
    pub(crate) text: String,
    /// The changes in it, and whether a person had cleared each up by then.
    seen: Vec<(String, bool)>,
}

impl News {
    pub(crate) async fn told(&self, db: &PgPool) {
        if self.seen.is_empty() {
            return;
        }
        let (ids, resolved): (Vec<&str>, Vec<bool>) =
            self.seen.iter().map(|(id, r)| (id.as_str(), *r)).unzip();
        // One that was cleared up since then is told once more.
        let done = sqlx::query(
            "UPDATE space_changes c SET told_at = now() FROM unnest($1::text[], $2::boolean[]) seen (id, resolved)
              WHERE c.id::text = seen.id AND (c.resolved_at IS NOT NULL) = seen.resolved AND c.told_at IS NULL",
        )
        .bind(ids)
        .bind(resolved)
        .execute(db)
        .await;
        if let Err(err) = done {
            tracing::error!(%err, "That proposed changes were told could not be noted");
        }
    }
}

/// What became of the changes that `user` proposed from this conversation and
/// was not told yet. Numbers and states only: what a server or another member
/// wrote is read with the tool, which marks it.
pub(crate) async fn news(db: &PgPool, user: &str, session: &str) -> News {
    type Told = (String, i32, String, String, i32, i32, Option<bool>);
    let found: Result<Vec<Told>, sqlx::Error> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT id::text, number, connection_name, state, {MADE}, {PLANNED}, happened FROM space_changes
          WHERE session_id::text = $1 AND requester_id::text = $2 AND finished_at IS NOT NULL AND told_at IS NULL
          ORDER BY number"
    )))
    .bind(session)
    .bind(user)
    .fetch_all(db)
    .await;
    let found = found.unwrap_or_else(|err| {
        tracing::error!(%err, "What became of proposed changes could not be read");
        Vec::new()
    });
    if found.is_empty() {
        return News::default();
    }
    let lines: Vec<String> = found
        .iter()
        .map(|(_, number, name, state, made, planned, happened)| {
            let end = match happened {
                Some(true) => {
                    "it was unclear; a person looked and noted that it was done".to_owned()
                }
                Some(false) => {
                    "it was unclear; a person looked and noted that it was not done".to_owned()
                }
                None => ending(state, *made, *planned),
            };
            format!("- #{number} in \"{name}\": {end}")
        })
        .collect();
    News {
        text: format!(
            "\n\n## Changes you proposed\nSince the last message these changes that you proposed here have ended or were cleared up. Tell the person. project_connections__changes shows what was answered or noted.\n{}\n",
            lines.join("\n")
        ),
        seen: found
            .into_iter()
            .map(|(id, .., happened)| (id, happened.is_some()))
            .collect(),
    }
}

/// `ctx` as [`filing`] needs it.
pub(crate) struct Asker<'a> {
    pub(crate) user: &'a str,
    pub(crate) session: &'a str,
}

impl<'a> From<&'a ToolContext> for Asker<'a> {
    fn from(ctx: &'a ToolContext) -> Self {
        Self {
            user: &ctx.user_id,
            session: &ctx.session_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change() -> Change {
        Change {
            id: "i".into(),
            workspace_id: "w".into(),
            number: 1,
            connection_id: "c".into(),
            connection_name: "Plants".into(),
            endpoint_revision: 1,
            protection_level: 1,
            requester_id: Some("u".into()),
            session_id: "s".into(),
            reason: "r".into(),
            replaces: None,
            digest: String::new(),
            expires_at: String::new(),
            created_at: String::new(),
            state: "waiting".into(),
            state_reason: None,
            decided_by: None,
            decided_at: None,
            comment: None,
            finished_at: None,
            resolved_by: None,
            resolved_at: None,
            happened: None,
            resolution_note: None,
            expired: false,
            late: false,
            made: 0,
            planned: 1,
        }
    }

    fn call() -> Call {
        Call {
            seq: 1,
            tool: "t".into(),
            tool_hash: "h".into(),
            arguments: "{}".into(),
            check_tool: Some("g".into()),
            check_hash: Some("h".into()),
            check_arguments: Some("{}".into()),
            before_text: Some("b".into()),
            before_hash: Some("h".into()),
            state: "pending".into(),
            result: None,
            answer_level: None,
            started_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn the_digest_covers_everything_an_approver_decides_about() {
        let same = digest(&change(), &[call()]);
        let changes: [fn(&mut Change); 11] = [
            |c| c.id = "x".into(),
            |c| c.workspace_id = "x".into(),
            |c| c.number = 2,
            |c| c.connection_id = "x".into(),
            |c| c.connection_name = "x".into(),
            |c| c.endpoint_revision = 2,
            |c| c.protection_level = 2,
            |c| c.requester_id = None,
            |c| c.session_id = "x".into(),
            |c| c.reason = "x".into(),
            |c| c.replaces = Some(1),
        ];
        for (i, edit) in changes.iter().enumerate() {
            let mut other = change();
            edit(&mut other);
            assert_ne!(digest(&other, &[call()]), same, "{i}");
        }
        let calls: [fn(&mut Call); 9] = [
            |c| c.seq = 2,
            |c| c.tool = "x".into(),
            |c| c.tool_hash = "x".into(),
            |c| c.arguments = "x".into(),
            |c| c.check_tool = None,
            |c| c.check_hash = None,
            |c| c.check_arguments = None,
            |c| c.before_text = None,
            |c| c.before_hash = None,
        ];
        for (i, edit) in calls.iter().enumerate() {
            let mut other = call();
            edit(&mut other);
            assert_ne!(digest(&change(), &[other]), same, "{i}");
        }
        assert_ne!(digest(&change(), &[call(), call()]), same);
        // What happens later is not part of it.
        let mut later = change();
        later.state = "approved".into();
        later.comment = Some("c".into());
        assert_eq!(digest(&later, &[call()]), same);
    }

    #[test]
    fn arguments_have_one_text_that_reads_back_the_same() {
        let a = json!({"b": [{"z": 1, "a": "\u{202e}x\u{0}é\n"}], "a": 18_446_744_073_709_551_615_u64, "c": 0.1, "d": -1.5e-7});
        let text = canonical(&a);
        assert!(
            text.starts_with(r#"{"a":18446744073709551615,"b":[{"a":""#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), a);
        let other: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(canonical(&other), text);
        let answer = |n: u64| answer_hash(&json!({"structuredContent": {"n": n}}));
        assert_ne!(answer(9_007_199_254_740_993), answer(9_007_199_254_740_992));
    }

    #[test]
    fn the_check_takes_its_arguments_from_the_call() {
        let mut release = Release {
            name: "update".into(),
            mode: "propose".into(),
            hash: String::new(),
            definition: "{}".into(),
            check_tool: Some("get".into()),
            check_arguments: Some(r#"{"id": "entry", "all": "deep"}"#.into()),
        };
        let args = json!({"entry": 7, "deep": false, "text": "x"});
        let found = check_arguments(&release, &args).unwrap();
        assert_eq!(found.as_deref(), Some(r#"{"all":false,"id":7}"#));
        let err = check_arguments(&release, &json!({"deep": true})).unwrap_err();
        assert!(err.contains("\"entry\""), "{err}");
        release.check_arguments = None;
        assert_eq!(check_arguments(&release, &args).unwrap(), None);
    }
}
