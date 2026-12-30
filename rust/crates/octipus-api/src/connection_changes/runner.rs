//! Runs approved changes: one at a time per connection, each call once, in
//! order. Several processes can do this on one database: a change belongs to
//! whoever holds its lease.
//!
//! A call is recorded as started before it is sent. If its end is not known
//! (no answer in time, the connection or this process ended), it is
//! `unclear`: it is never sent again, and nothing else runs on the connection
//! until a person has noted what happened.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool};

use super::{
    Call, Change, LATE, TOO_LATE, answer_hash, calls, locked, may_decide, obstacle, protection_on,
    role, select, settle,
};
use crate::AppState;
use crate::space_bridge::{self, Order, Sent};
use crate::turn_tools::tool_hosts::project_connections::text_of;

/// How long a change stays with a process that no longer says anything.
const LEASE_SECONDS: f64 = if cfg!(test) { 3.0 } else { 60.0 };
const RENEW: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 10_000 });

/// Why a change that was handed back or taken over is not touched.
const LOST: &str = "This process no longer runs the change.";

/// Starts what is approved for `connection`, in the background.
pub(crate) fn kick(state: &Arc<AppState>, connection: &str) {
    let (state, connection) = (Arc::clone(state), connection.to_owned());
    tokio::spawn(async move { drain(&state, &connection).await });
}

/// The regular look at all changes: what waited too long ends, what another
/// process left behind is taken up, and approved ones start.
pub(crate) async fn tick(state: &Arc<AppState>) {
    let Ok(db) = state.db() else { return };
    let waiting = async {
        end_late(db, None).await?;
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT connection_id::text FROM space_changes
              WHERE state = 'approved' OR (state = 'running' AND lease_until < now())",
        )
        .fetch_all(db)
        .await
    };
    match waiting.await {
        Ok(connections) => connections.iter().for_each(|id| kick(state, id)),
        Err(err) => tracing::error!(%err, "Looking for proposed changes failed"),
    }
}

/// Ends what has waited too long, of `connection` or of all.
async fn end_late(db: &PgPool, connection: Option<&str>) -> Result<(), sqlx::Error> {
    let connection = connection.unwrap_or_default();
    for (which, end, why) in [
        ("state = 'waiting' AND expires_at <= now()", "expired", None),
        (
            &*format!("state = 'approved' AND {LATE}"),
            "stopped",
            Some(TOO_LATE),
        ),
    ] {
        let filter = format!("{which} AND $1 IN ('', connection_id::text)");
        for found in select(db, &filter, (connection, "")).await? {
            let mut tx = db.begin().await?;
            locked(&mut tx, &found.id).await?;
            let same = format!("id = $2::uuid AND {filter}");
            let still = select(&mut *tx, &same, (connection, &found.id)).await?;
            if let Some(change) = still.into_iter().next() {
                settle(&mut tx, &change, end, why).await?;
            }
            tx.commit().await?;
        }
    }
    Ok(())
}

/// Runs what is approved for `connection` until nothing is left that can.
pub(crate) async fn drain(state: &Arc<AppState>, connection: &str) {
    let work = async {
        let db = state
            .db()
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        recover(db, connection).await?;
        end_late(db, Some(connection)).await?;
        while let Some((change, lease)) = claim(db, connection).await? {
            if !run(state, db, &change, &lease).await? {
                break;
            }
        }
        Ok::<_, sqlx::Error>(())
    };
    if let Err(err) = work.await {
        tracing::error!(%err, connection, "Running approved changes failed");
    }
}

/// Takes back what a process left that has ended: a call it may have sent
/// makes the change unclear. If all of them are done, so is the change, however
/// late that is found. Else it can start or go on.
async fn recover(db: &PgPool, connection: &str) -> Result<(), sqlx::Error> {
    let filter = "connection_id = $1::uuid AND state = 'running' AND lease_until < now()";
    let Some(found) = select(db, filter, (connection, "")).await?.pop() else {
        return Ok(());
    };
    let mut tx = db.begin().await?;
    locked(&mut tx, &found.id).await?;
    // Another process may have been faster.
    let Some(change) = select(&mut *tx, filter, (connection, "")).await?.pop() else {
        return Ok(());
    };
    let why = "Octipus ended while the answer was still open.";
    let sent = sqlx::query(
        "UPDATE space_change_calls SET state = 'unclear', result = $2, finished_at = now()
          WHERE change_id = $1::uuid AND state = 'started'",
    )
    .bind(&change.id)
    .bind(why)
    .execute(&mut *tx)
    .await?;
    if sent.rows_affected() > 0 {
        settle(&mut tx, &change, "unclear", Some(why)).await?;
    } else if change.made == change.planned {
        settle(&mut tx, &change, "done", None).await?;
    } else {
        hand_back(&mut tx, &change).await?;
    }
    tx.commit().await
}

async fn hand_back(c: &mut sqlx::PgConnection, change: &Change) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE space_changes SET state = 'approved', lease = NULL, lease_until = NULL WHERE id = $1::uuid",
    )
    .bind(&change.id)
    .execute(c)
    .await?;
    Ok(())
}

/// The oldest approved change of `connection`, now this process's, unless
/// another one runs or is unclear, or the connection cannot be used.
async fn claim(db: &PgPool, connection: &str) -> Result<Option<(Change, String)>, sqlx::Error> {
    // Paused ones wait. A removed one goes on, to be stopped with its reason.
    let row = space_bridge::row(db, connection).await?;
    if row.is_some_and(|r| matches!(r.state.as_str(), "paused" | "orphaned")) {
        return Ok(None);
    }
    let lease = uuid::Uuid::new_v4().to_string();
    let claimed: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE space_changes SET state = 'running', lease = $2::uuid,
           lease_until = now() + make_interval(secs => $3)
          WHERE id = (SELECT id FROM space_changes WHERE connection_id = $1::uuid AND state = 'approved'
                       AND NOT {LATE} ORDER BY decided_at, number LIMIT 1 FOR UPDATE)
            AND state = 'approved' RETURNING id::text",
    )))
    .bind(connection)
    .bind(&lease)
    .bind(LEASE_SECONDS)
    .fetch_optional(db)
    .await;
    let id = match claimed {
        Ok(id) => id,
        // `space_changes_one_running_idx`: one at a time.
        Err(sqlx::Error::Database(err)) if err.is_unique_violation() => None,
        Err(err) => return Err(err),
    };
    let Some(id) = id else { return Ok(None) };
    let change = select(db, "id = $1::uuid", (&id, "")).await?.pop();
    Ok(change.map(|c| (c, lease)))
}

/// Ends with the value.
struct Renewal(tokio::task::JoinHandle<()>);

impl Drop for Renewal {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Renewal {
    fn start(db: &PgPool, id: &str, lease: &str) -> Self {
        let (db, id, lease) = (db.clone(), id.to_owned(), lease.to_owned());
        Self(tokio::spawn(async move {
            loop {
                tokio::time::sleep(RENEW).await;
                let renewed = sqlx::query(
                    "UPDATE space_changes SET lease_until = now() + make_interval(secs => $3)
                      WHERE id = $1::uuid AND lease = $2::uuid AND lease_until > now()",
                )
                .bind(&id)
                .bind(&lease)
                .bind(LEASE_SECONDS)
                .execute(&db)
                .await;
                match renewed {
                    Ok(done) if done.rows_affected() == 0 => return,
                    Ok(_) => {}
                    Err(err) => tracing::warn!(%err, id, "Renewing the lease of a change failed"),
                }
            }
        }))
    }
}

/// The change with its row locked, if `lease` still holds it.
async fn held(
    c: &mut sqlx::PgConnection,
    id: &str,
    lease: &str,
) -> Result<Option<Change>, sqlx::Error> {
    locked(&mut *c, id).await?;
    let filter = "id = $1::uuid AND lease = $2::uuid AND state = 'running' AND lease_until > now()";
    Ok(select(&mut *c, filter, (id, lease)).await?.pop())
}

/// Makes the calls of `change` that are not done. False: nothing more can run
/// on this connection now.
async fn run(
    state: &Arc<AppState>,
    db: &PgPool,
    change: &Change,
    lease: &str,
) -> Result<bool, sqlx::Error> {
    let _renewal = Renewal::start(db, &change.id, lease);
    for call in calls(db, &change.id).await? {
        if call.state != "pending" {
            continue;
        }
        let sent = send(state, db, change, &call, lease).await;
        let (call_state, end, text) = match sent {
            Sent::Answer(answer) if answer["isError"] == true => {
                ("failed", Some("failed"), text_of(&answer))
            }
            Sent::Answer(answer) => ("done", None, text_of(&answer)),
            Sent::Refused(why) => ("failed", Some("failed"), why),
            Sent::Lost(why) => ("unclear", Some("unclear"), why),
            Sent::Held(why) => return not_sent(db, change, lease, &why).await,
        };
        let mut tx = db.begin().await?;
        let Some(change) = held(&mut tx, &change.id, lease).await? else {
            // Whoever took over has marked the call as unclear.
            tracing::warn!(
                change = change.id,
                call_state,
                "The lease of a change ended during a call"
            );
            return Ok(false);
        };
        end_call(&mut tx, &change, call.seq, call_state, &text).await?;
        if let Some(end) = end {
            let why = match end {
                "unclear" => Some(&*text),
                _ => None,
            };
            settle(&mut tx, &change, end, why).await?;
            tx.commit().await?;
            return Ok(end != "unclear");
        }
        tx.commit().await?;
    }
    let mut tx = db.begin().await?;
    if let Some(change) = held(&mut tx, &change.id, lease).await? {
        settle(&mut tx, &change, "done", None).await?;
    }
    tx.commit().await?;
    Ok(true)
}

async fn end_call(
    c: &mut sqlx::PgConnection,
    change: &Change,
    seq: i32,
    state: &str,
    text: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE space_change_calls SET state = $3, result = $4, finished_at = now(),
           answer_level = GREATEST(answer_level, (SELECT protection_level FROM space_connections WHERE id = $5::uuid))
          WHERE change_id = $1::uuid AND seq = $2",
    )
    .bind(&change.id)
    .bind(seq)
    .bind(state)
    .bind(text.replace('\0', "\u{fffd}"))
    .bind(&change.connection_id)
    .execute(c)
    .await?;
    Ok(())
}

/// Nothing was sent for the next call: the change stops, or waits again if
/// the connection was only paused meanwhile.
async fn not_sent(
    db: &PgPool,
    change: &Change,
    lease: &str,
    why: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let Some(change) = held(&mut tx, &change.id, lease).await? else {
        return Ok(false);
    };
    let row = space_bridge::row(&mut *tx, &change.connection_id).await?;
    let waits = row.is_some_and(|r| matches!(r.state.as_str(), "paused" | "orphaned"));
    let started = calls(&mut *tx, &change.id)
        .await?
        .into_iter()
        .find(|c| c.state == "started");
    if let Some(call) = started {
        // Refused by the connection itself, after it was recorded.
        end_call(
            &mut tx,
            &change,
            call.seq,
            "failed",
            &format!("Not sent. {why}"),
        )
        .await?;
        settle(&mut tx, &change, "stopped", Some(why)).await?;
    } else if waits {
        hand_back(&mut tx, &change).await?;
    } else {
        settle(&mut tx, &change, "stopped", Some(why)).await?;
    }
    tx.commit().await?;
    Ok(!waits)
}

/// Compares the entry, then records the call as started and sends it.
async fn send(
    state: &Arc<AppState>,
    db: &PgPool,
    change: &Change,
    call: &Call,
    lease: &str,
) -> Sent {
    let parsed = |text: &str| serde_json::from_str::<Value>(text);
    let Ok(arguments) = parsed(&call.arguments) else {
        return Sent::Held("The stored arguments cannot be read.".to_owned());
    };
    let check = match (&call.check_tool, &call.check_hash, &call.check_arguments) {
        (Some(tool), Some(hash), Some(args)) => match parsed(args) {
            Ok(args) => Some((tool.clone(), hash.clone(), args)),
            Err(_) => return Sent::Held("The stored check cannot be read.".to_owned()),
        },
        _ => None,
    };
    let order = Order {
        tool: call.tool.clone(),
        hash: call.tool_hash.clone(),
        arguments,
        check,
    };
    let same = |entry: &Value| {
        if entry["isError"] == true {
            return Err(format!(
                "The entry for call {} can no longer be read.",
                call.seq
            ));
        }
        if call.before_hash.as_deref() == Some(&answer_hash(entry)) {
            return Ok(());
        }
        Err(format!(
            "The entry for call {} was changed after this was proposed.",
            call.seq
        ))
    };
    let go = async || {
        let protection = protection_on(state).await;
        start(db, protection, change, call.seq, lease)
            .await
            .unwrap_or_else(|err| {
                tracing::error!(%err, "Recording a call of a change failed");
                Err("The call could not be recorded, so it was not sent.".to_owned())
            })
    };
    space_bridge::send(state, &change.connection_id, order, same, go).await
}

/// Records call `seq` as started if everything still allows it.
async fn start(
    db: &PgPool,
    protection: bool,
    change: &Change,
    seq: i32,
    lease: &str,
) -> Result<Result<(), String>, sqlx::Error> {
    let mut tx = db.begin().await?;
    let Some(now) = held(&mut tx, &change.id, lease).await? else {
        return Ok(Err(LOST.to_owned()));
    };
    if now.late {
        return Ok(Err(TOO_LATE.to_owned()));
    }
    let stored = calls(&mut *tx, &now.id).await?;
    if let Some(why) = obstacle(&mut tx, protection, &now, &stored).await? {
        return Ok(Err(why));
    }
    let approver = match &now.decided_by {
        Some(id) => role(&mut tx, &now.workspace_id, id).await?,
        None => None,
    };
    if !approver.is_some_and(|r| may_decide(&r)) {
        return Ok(Err(
            "Whoever approved it is no longer an owner or editor here.".to_owned(),
        ));
    }
    if let Some(why) = space_bridge::row(&mut *tx, &now.connection_id)
        .await?
        .and_then(|r| r.unusable())
    {
        return Ok(Err(why));
    }
    let started = sqlx::query(
        "UPDATE space_change_calls SET state = 'started', started_at = now(),
           answer_level = (SELECT protection_level FROM space_connections WHERE id = $3::uuid)
          WHERE change_id = $1::uuid AND seq = $2 AND state = 'pending'",
    )
    .bind(&now.id)
    .bind(seq)
    .bind(&now.connection_id)
    .execute(&mut *tx)
    .await?;
    if started.rows_affected() != 1 {
        return Ok(Err("This call was already sent.".to_owned()));
    }
    tx.commit().await?;
    Ok(Ok(()))
}
