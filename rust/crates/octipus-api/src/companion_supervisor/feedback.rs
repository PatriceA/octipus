//! `tickCompanionFeedback` (`feedback.ts`): deferred reports, then the
//! deterministic notices (they need no model call) and the incident
//! decisions of each owner who is not in quiet hours. Notice ids are derived
//! from what they say, so a crash or a repeated sweep never tells twice.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::Utc;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use super::decisions::{Incident, raise};
use super::quiet::Quiet;
use super::{Error, Scope};
use crate::AppState;
use crate::routes::channels::delivery;
use crate::routes::channels::registry::Outbound;

const LIVE: &str = "('queued','active','waiting','needs_decision')";

static CURSOR: Mutex<Option<String>> = Mutex::new(None);

/// `notificationId`: the UUID-v4-shaped id of a notice's identity.
pub(crate) fn notice_id(identity: &str) -> String {
    let h = format!("{:x}", Sha256::digest(format!("companion:{identity}")));
    format!(
        "{}-{}-4{}-8{}-{}",
        &h[..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

/// One feedback sweep; runs even while an activation is `launched`.
///
/// # Errors
/// A failed query; the next tick retries.
pub(crate) async fn tick(state: &Arc<AppState>) -> Result<(), Error> {
    super::reports::deliver_deferred(state, Utc::now()).await?;
    let Ok(db) = state.db() else {
        return Ok(());
    };
    let after = CURSOR
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let configs: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT c.id::text, c.user_id::text, c.workspace_id::text, c.supervisor_session_id::text, c.options::text
           FROM companion_settings c JOIN users u ON u.id = c.user_id JOIN workspaces w ON w.id = c.workspace_id
          WHERE c.enabled AND u.is_active AND w.kind = 'personal' AND w.user_id = c.user_id AND w.archived_at IS NULL
            AND ($1::text IS NULL OR c.id::text > $1)
          ORDER BY c.id::text LIMIT 100",
    )
    .bind(after)
    .fetch_all(db)
    .await?;
    *CURSOR.lock().unwrap_or_else(PoisonError::into_inner) =
        (configs.len() == 100).then(|| configs[99].0.clone());
    for (_, user, workspace, supervisor, options) in configs {
        let options: Value = serde_json::from_str(&options).unwrap_or(Value::Null);
        if Quiet::of(&options).active(db, Utc::now()).await {
            continue;
        }
        let scope = Scope {
            user_id: user,
            workspace_id: workspace,
        };
        let chats = options
            .get("notifyChats")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // One owner's failure must not stop the others' sweep.
        if let Err(err) = sweep(state, db, &scope, supervisor.as_deref(), chats).await {
            tracing::error!(%err, user = %scope.user_id, "Companion feedback sweep failed for an owner");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)] // one owner's sweep, as Node's
async fn sweep(
    state: &Arc<AppState>,
    db: &PgPool,
    scope: &Scope,
    supervisor: Option<&str>,
    chats: bool,
) -> Result<(), Error> {
    let (user, ws) = (&scope.user_id, &scope.workspace_id);
    let mut targets: Option<Vec<(String, String)>> = None;
    let live: HashSet<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id::text FROM companion_goals WHERE user_id = $1::uuid AND workspace_id = $2::uuid AND state IN {LIVE}"
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let goals: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM companion_goals WHERE user_id = $1::uuid AND workspace_id = $2::uuid AND state = 'completed'
            -- A light thread passed no checks: its owner marked it done.
            AND kind = 'goal' AND updated_at > now() - interval '7 days'",
    )
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    let incidents: Vec<(String, String, String, i32, i64, String)> = sqlx::query_as(
        "SELECT i.id::text, i.goal_id::text, i.state, i.revision, jsonb_array_length(i.strategies), i.summary
           FROM companion_incidents i JOIN companion_goals g ON g.id = i.goal_id
          WHERE g.user_id = $1::uuid AND g.workspace_id = $2::uuid AND i.state IN ('resolved','escalated')
            AND (i.state = 'escalated' OR i.updated_at > now() - interval '7 days')",
    )
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    // A budget gate can prevent model wake-ups too. Report a blocked queued
    // handoff deterministically; do not require another model call to notice it.
    let waiting: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT a.id::text, g.id::text FROM companion_actions a JOIN companion_goals g ON g.id = a.goal_id
          WHERE g.user_id = $1::uuid AND g.workspace_id = $2::uuid AND g.state IN {LIVE}
            -- A thread that waits for its turn says so in the thread list.
            AND g.kind = 'goal' AND a.status = 'queued' AND a.result LIKE 'Waiting:%'"
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    for (action, goal) in waiting {
        notice(
            db, scope, chats, &mut targets, &format!("waiting:{action}"), "Companion handoff has not started",
            "A queued instruction is waiting on a prerequisite. Open Companion to see its delivery status and reason.",
            &json!({"goalId": goal, "actionId": action, "href": format!("/companion?goal={goal}")}),
        )
        .await;
    }
    let failures: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT p.id::text, g.id::text,
           coalesce((SELECT max(e.seq) FROM companion_events e WHERE e.goal_id = g.id AND e.source_id = p.id::text
             AND e.kind = 'pipelines' AND e.state <> 'failed'), 0)::text
         FROM pipelines p JOIN companion_session_links l ON l.session_id = p.session_id
           JOIN companion_goals g ON g.id = l.goal_id
          WHERE p.user_id = $1::uuid AND p.workspace_id = $2::uuid AND p.status::text = 'failed'
            AND g.user_id = $1::uuid AND g.workspace_id = $2::uuid AND l.active AND g.state IN {LIVE}
            AND (l.pipeline_id = p.id OR (l.pipeline_id IS NULL AND NOT EXISTS (
              SELECT 1 FROM pipelines newer WHERE newer.session_id = p.session_id AND newer.user_id = $1::uuid
                AND newer.workspace_id = $2::uuid AND (newer.created_at, newer.id) > (p.created_at, p.id))))"
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    for (pipeline, goal, attempt) in failures {
        notice(
            db, scope, chats, &mut targets, &format!("failed:{goal}:{pipeline}:{attempt}"), "Companion observed a failed pipeline",
            "A supervised pipeline needs attention. Its latest recorded failure is available in Companion; no successful continuation is implied.",
            &json!({"goalId": goal, "pipelineId": pipeline, "href": format!("/companion?goal={goal}")}),
        )
        .await;
    }
    let verified = goals
        .iter()
        .map(|g| (g.clone(), g.clone(), "completed"))
        .chain(
            incidents
                .iter()
                .filter(|i| i.2 == "resolved")
                .map(|i| (i.0.clone(), i.1.clone(), "resolved")),
        );
    // An escalation is asked as an approval instead: answerable in the app,
    // from a phone and from chat.
    for (id, goal, state) in verified {
        notice(
            db,
            scope,
            chats,
            &mut targets,
            &format!("{id}:{state}"),
            "Companion progress verified",
            if state == "completed" {
                "A supervised goal passed its acceptance checks."
            } else {
                "A supervised recovery passed its runtime check."
            },
            &json!({"goalId": goal, "href": "/companion"}),
        )
        .await;
    }
    let escalated: Vec<Incident> = incidents
        .into_iter()
        .filter(|i| i.2 == "escalated")
        .map(|(id, goal_id, _, revision, strategies, summary)| Incident {
            id,
            goal_id,
            revision,
            strategies,
            summary,
        })
        .collect();
    raise(state, scope, supervisor, &escalated, &live).await
}

/// The owner's verified private chats (`ownerTargets`), once per sweep.
async fn owner_chats(db: &PgPool, user: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT channel_type, external_id FROM channel_identities
          WHERE user_id = $1::uuid AND verified_at IS NOT NULL AND channel_type = ANY($2) ORDER BY created_at, id",
    )
    .bind(user)
    .bind(delivery::EXTERNAL.map(str::to_owned).to_vec())
    .fetch_all(db)
    .await
    .unwrap_or_default()
}

/// One content-minimized notice: stored once per durable id (crash and sweep
/// duplicates are dropped), then sent to the owner's linked chats when they
/// turned chat notices on.
// ponytail: no live push of the stored row to connected clients; the gateway owns that.
#[allow(clippy::too_many_arguments)] // one notice's identity and text
async fn notice(
    db: &PgPool,
    scope: &Scope,
    chats: bool,
    targets: &mut Option<Vec<(String, String)>>,
    identity: &str,
    title: &str,
    body: &str,
    metadata: &Value,
) {
    let stored: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(
        "INSERT INTO notifications (id, user_id, workspace_id, type, title, body, metadata)
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'companion', $4, $5, $6::jsonb) ON CONFLICT DO NOTHING RETURNING id::text",
    )
    .bind(notice_id(identity))
    .bind(&scope.user_id)
    .bind(&scope.workspace_id)
    .bind(title)
    .bind(body)
    .bind(metadata.to_string())
    .fetch_optional(db)
    .await;
    match stored {
        Ok(Some(_)) if chats => {}
        Ok(_) => return,
        Err(err) => return tracing::error!(%err, identity, "Companion notice could not be stored"),
    }
    if targets.is_none() {
        *targets = Some(owner_chats(db, &scope.user_id).await);
    }
    for (kind, id) in targets.iter().flatten() {
        let msg = Outbound::text(format!("{title}\n{body}"));
        let (sent, _) = delivery::deliver_durably(
            db,
            &scope.user_id,
            kind,
            id,
            &msg,
            "notification",
            false,
            &json!({"type": "companion"}),
        )
        .await;
        if let Err((_, err)) = sent {
            tracing::warn!(%err, kind, "Companion notice was not delivered to a chat");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::notice_id;

    #[test]
    fn notice_ids_are_stable_v4_shaped_uuids() {
        let id = notice_id("waiting:a1");
        assert_eq!(id, notice_id("waiting:a1"));
        assert_ne!(id, notice_id("waiting:a2"));
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert_eq!(&id[19..20], "8");
    }
}
