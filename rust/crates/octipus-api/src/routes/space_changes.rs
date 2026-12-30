//! The proposed changes of a shared space (`/api/spaces/{id}/changes`,
//! [`crate::connection_changes`]). Every member but a guest reads them.
//! Owners and editors decide, and whoever proposed one withdraws it: signed
//! in, in person, so no agent, token or program can.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::HeaderMap;
use octipus_models::js;
use serde_json::{Value, json};

use super::space_connections::in_person;
use super::spaces::{
    Out, Sp, actor, boolean, display_names, done, invalid, literal, object, refuse, require_member,
    string,
};
use crate::AppState;
use crate::connection_changes::{self as changes, Call, Change, Decision, may_decide, runner};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};
use crate::space_bridge;

const PAGE: usize = 50;
const OPEN: &str =
    "(state IN ('waiting', 'approved', 'running') OR (state = 'unclear' AND resolved_at IS NULL))";

/// The caller's id and role, for a member who may see changes.
async fn reader(sp: &Sp<'_>, p: &Principal, ws: &str) -> Out<(String, String)> {
    let user = actor(p)?;
    let m = require_member(sp, &user, ws, "read").await?;
    if m.role == "guest" || m.scope.is_some() {
        return refuse("forbidden_role", "Guests do not see the changes of a space");
    }
    Ok((user, m.role))
}

fn person(names: &HashMap<String, String>, id: Option<&String>) -> Value {
    id.map_or(Value::Null, |id| json!({ "id": id, "name": names.get(id) }))
}

async fn names(sp: &Sp<'_>, found: &[Change]) -> Out<HashMap<String, String>> {
    let mut ids: Vec<String> = found
        .iter()
        .flat_map(|c| [&c.requester_id, &c.decided_by, &c.resolved_by])
        .flatten()
        .cloned()
        .collect();
    ids.sort();
    ids.dedup();
    let mut c = sp.db.acquire().await?;
    Ok(display_names(&mut c, &ids).await?.into_iter().collect())
}

fn summary(c: &Change, names: &HashMap<String, String>) -> Value {
    json!({
        "id": c.id,
        "number": c.number,
        "connection": { "id": c.connection_id, "name": c.connection_name },
        "state": c.state,
        "stateReason": c.state_reason,
        "callsDone": c.made,
        "callsTotal": c.planned,
        "requester": person(names, c.requester_id.as_ref()),
        "createdAt": c.created_at,
        "expiresAt": c.expires_at,
        "decidedBy": person(names, c.decided_by.as_ref()),
        "decidedAt": c.decided_at,
        "finishedAt": c.finished_at,
        "resolvedAt": c.resolved_at,
    })
}

/// Arguments as an approver reads them: every value in full, one per line.
fn readable(arguments: &str) -> String {
    serde_json::from_str::<Value>(arguments)
        .map_or_else(|_| arguments.to_owned(), |v| format!("{v:#}"))
}

fn call_json(c: &Call, title: Option<&str>) -> Value {
    json!({
        "tool": c.tool,
        "title": title,
        "arguments": readable(&c.arguments),
        "check": c.check_tool.as_ref().map(|tool| json!({
            "tool": tool,
            "arguments": c.check_arguments.as_deref().map(readable),
            "before": c.before_text,
        })),
        "state": c.state,
        "result": c.result,
        "startedAt": c.started_at,
        "finishedAt": c.finished_at,
    })
}

fn protection(sp: &Sp<'_>) -> bool {
    let on = &sp.settings().modules_enabled;
    on.iter().any(|m| m == crate::protection_policy::MODULE)
}

async fn detail(sp: &Sp<'_>, user: &str, role: &str, change: &Change) -> Out<Reply> {
    let names = names(sp, std::slice::from_ref(change)).await?;
    let mut c = sp.db.acquire().await?;
    let calls = changes::calls(&mut *c, &change.id).await?;
    let own = change.requester_id.as_deref() == Some(user);
    let waiting = change.state == "waiting" && !change.expired;
    let open = waiting || change.state == "approved";
    let obstacle = if open {
        changes::obstacle(&mut c, protection(sp), change, &calls).await?
    } else {
        None
    };
    // The same call in an earlier change that was sent, whatever came of it;
    // as JSON, where 1.0 is 1.
    // One that failed in a stopped change was held back in the last moment.
    let before: Vec<i32> = if open {
        sqlx::query_scalar(
            "SELECT DISTINCT o.number FROM space_change_calls mine
               JOIN space_change_calls other ON other.tool = mine.tool AND other.arguments::jsonb = mine.arguments::jsonb
                AND other.change_id <> mine.change_id AND other.state <> 'pending'
               JOIN space_changes o ON o.id = other.change_id AND NOT (other.state = 'failed' AND o.state = 'stopped')
              WHERE mine.change_id = $1::uuid AND o.connection_id = $2::uuid ORDER BY o.number",
        )
        .bind(&change.id)
        .bind(&change.connection_id)
        .fetch_all(&mut *c)
        .await?
    } else {
        Vec::new()
    };
    let releases = space_bridge::releases(&mut *c, &change.connection_id).await?;
    let title = |call: &Call| {
        let release = releases
            .iter()
            .find(|r| r.name == call.tool && r.hash == call.tool_hash)?;
        let shown: Value = serde_json::from_str(&release.definition).ok()?;
        shown.get("description")?.as_str().map(str::to_owned)
    };
    let row = space_bridge::row(&mut *c, &change.connection_id).await?;
    let mut out = summary(change, &names);
    let decides = may_decide(role);
    for (key, value) in [
        ("reason", json!(change.reason)),
        ("digest", json!(change.digest)),
        ("protectionLevel", json!(change.protection_level)),
        ("replaces", json!(change.replaces)),
        ("comment", json!(change.comment)),
        ("happened", json!(change.happened)),
        ("resolvedBy", person(&names, change.resolved_by.as_ref())),
        ("resolutionNote", json!(change.resolution_note)),
        ("connectionState", json!(row.map(|r| r.state))),
        ("obstacle", json!(obstacle)),
        ("madeBefore", json!(before)),
        ("own", json!(own)),
        ("canDecide", json!(waiting && decides)),
        (
            "canWithdraw",
            json!(
                (change.state == "waiting" && own)
                    || (change.state == "approved" && (own || decides))
            ),
        ),
        (
            "canResolve",
            json!(change.state == "unclear" && change.resolved_at.is_none() && decides),
        ),
        (
            "calls",
            calls
                .iter()
                .map(|c| call_json(c, title(c).as_deref()))
                .collect(),
        ),
    ] {
        out[key] = value;
    }
    Ok(Reply::ok(out))
}

async fn find(sp: &Sp<'_>, ws: &str, id: &str) -> Out<Change> {
    let found = if is_uuid(id) && is_uuid(ws) {
        changes::select(sp.db, "id = $1::uuid AND workspace_id = $2::uuid", (id, ws)).await?
    } else {
        Vec::new()
    };
    match found.into_iter().next() {
        Some(change) => Ok(change),
        None => refuse("not_found", "Change not found"),
    }
}

// ── routes ───────────────────────────────────────────────────────────────

/// `GET /api/spaces/{id}/changes`: what is open (`view=open`, oldest first)
/// or the log of what has ended (`view=log`, newest first, `before` a number).
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    done(
        async {
            let sp = Sp::new(&state).await?;
            let (_, role) = reader(&sp, &p, &id).await?;
            let query: HashMap<String, String> =
                url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
                    .into_owned()
                    .collect();
            let log = match query.get("view").map(String::as_str) {
                None | Some("open") => false,
                Some("log") => true,
                _ => return Err(invalid()),
            };
            let before = match query.get("before") {
                None => i32::MAX,
                Some(n) => n.parse::<i32>().map_err(|_| invalid())?,
            };
            let filter = if log {
                format!("workspace_id = $1::uuid AND number < $2::int AND NOT {OPEN} ORDER BY number DESC LIMIT {}", PAGE + 1)
            } else {
                format!("workspace_id = $1::uuid AND number < $2::int AND {OPEN} ORDER BY number")
            };
            let mut found = changes::select(sp.db, &filter, (&id, &before.to_string())).await?;
            let more = log && found.len() > PAGE;
            if more {
                found.truncate(PAGE);
            }
            let names = names(&sp, &found).await?;
            Ok(Reply::ok(json!({
                "changes": found.iter().map(|c| summary(c, &names)).collect::<Vec<_>>(),
                "more": more,
                "canDecide": may_decide(&role),
            })))
        }
        .await,
    )
}

/// `GET /api/spaces/{id}/changes/{connectionChangeId}`.
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, change)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let sp = Sp::new(&state).await?;
            let (user, role) = reader(&sp, &p, &id).await?;
            let change = find(&sp, &id, &change).await?;
            detail(&sp, &user, &role, &change).await
        }
        .await,
    )
}

/// `POST /api/spaces/{id}/changes/{connectionChangeId}/decision`: `digest` is
/// that of the change the person was shown. An approved change starts at once.
pub(crate) async fn decide(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, change)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["decision", "digest", "comment"])?;
            let decision = match literal(&b, "decision", &["approve", "return", "reject"], true)? {
                Some("approve") => Decision::Approve,
                Some("return") => Decision::Return,
                _ => Decision::Reject,
            };
            let digest = string(&b, "digest", (64, 64), true)?.unwrap_or_default();
            let comment = string(&b, "comment", (0, 2000), false)?
                .map(js::trim)
                .filter(|c| !c.is_empty());
            if decision == Decision::Return && comment.is_none() {
                return refuse(
                    "invalid_input",
                    "Say in the comment what should be different",
                );
            }
            let sp = Sp::new(&state).await?;
            let user = in_person(&sp, &p, &headers)?;
            let role = require_member(&sp, &user, &id, "write").await?.role;
            let found = find(&sp, &id, &change).await?;
            changes::decide(
                sp.db,
                protection(&sp),
                &user,
                (&id, &found.id),
                decision,
                digest,
                comment,
            )
            .await?;
            if decision == Decision::Approve {
                runner::kick(&state, &found.connection_id);
            }
            detail(&sp, &user, &role, &find(&sp, &id, &found.id).await?).await
        }
        .await,
    )
}

/// `POST /api/spaces/{id}/changes/{connectionChangeId}/withdraw`.
pub(crate) async fn withdraw(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, change)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    done(
        async {
            let sp = Sp::new(&state).await?;
            let user = in_person(&sp, &p, &headers)?;
            // Whoever proposed it may do this in any role, also a lower one now.
            let (_, role) = reader(&sp, &p, &id).await?;
            let found = find(&sp, &id, &change).await?;
            changes::withdraw(sp.db, &user, (&id, &found.id)).await?;
            detail(&sp, &user, &role, &find(&sp, &id, &found.id).await?).await
        }
        .await,
    )
}

/// `POST /api/spaces/{id}/changes/{connectionChangeId}/resolve`: what a person
/// found out about an unclear change.
pub(crate) async fn resolve(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, change)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["happened", "note"])?;
            let happened = boolean(&b, "happened")?.ok_or_else(invalid)?;
            let note =
                js::trim(string(&b, "note", (0, 2000), false)?.unwrap_or_default()).to_owned();
            let sp = Sp::new(&state).await?;
            let user = in_person(&sp, &p, &headers)?;
            let role = require_member(&sp, &user, &id, "write").await?.role;
            let found = find(&sp, &id, &change).await?;
            changes::resolve(sp.db, &user, (&id, &found.id), happened, &note).await?;
            runner::kick(&state, &found.connection_id);
            detail(&sp, &user, &role, &find(&sp, &id, &found.id).await?).await
        }
        .await,
    )
}
