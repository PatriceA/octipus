//! The incident state machine of Companion supervision
//! (`CompanionSupervisionRepository`: `detectIncident`, `reopenIncident`,
//! `beginVerification`, `advanceIncident`): detecting → repairing → verifying
//! → resolved | escalated, each step a revision compare-and-set on the
//! incident row.
//!
//! `strategies` is append-only and the dispatcher authorizes a queued repair
//! only while the incident is `repairing` with `jsonb_array_length(strategies)
//! = strategy_index` (`companion_dispatch::AUTHORIZED`): never rewrite or
//! shrink it. Every statement is scoped by the owner's user and workspace
//! (through the goal, locked first).

use octipus_models::js;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};

use crate::companion_supervisor::Scope;
use crate::pipeline::workspace::is_uuid;
use crate::routes::companion::drizzle;

type Tx = Transaction<'static, Postgres>;

/// `CompanionSupervisionError(code, message)`, or the database failing.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("{1}")]
    Refused(&'static str, String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

pub(crate) type R<T> = Result<T, Error>;

/// The supervisor authority a write is bound to: the settings row and the
/// revision it was read at (`None`: the owner's own agent).
pub(crate) type Authority<'a> = Option<(&'a str, i64)>;

fn refuse<T>(code: &'static str, message: &str) -> R<T> {
    Err(Error::Refused(code, message.to_owned()))
}

fn sha(text: &str) -> String {
    use std::fmt::Write;
    Sha256::digest(text.as_bytes())
        .iter()
        .fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().into()
}

fn strategies(incident: &Value) -> Vec<String> {
    incident["strategies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(str::to_owned))
        .collect()
}

/// `assertScope` and `assertAuthority`, in a new transaction.
async fn begin(db: &PgPool, s: &Scope, authority: Authority<'_>) -> R<Tx> {
    let mut tx = db.begin().await?;
    let scope: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM workspaces w JOIN users u ON u.id = w.user_id
         WHERE w.id = $1::uuid AND w.user_id = $2::uuid AND w.kind = 'personal'
           AND w.archived_at IS NULL AND u.is_active = true AND u.kind = 'local' FOR SHARE",
    )
    .bind(&s.workspace_id)
    .bind(&s.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if scope.is_none() {
        return refuse(
            "scope_unavailable",
            "Companion supervision requires your active personal workspace",
        );
    }
    if let Some((settings_id, revision)) = authority {
        let row: Option<(bool, String, i32)> = sqlx::query_as(
            "SELECT enabled, autonomy, revision FROM companion_settings
             WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid FOR SHARE",
        )
        .bind(settings_id)
        .bind(&s.user_id)
        .bind(&s.workspace_id)
        .fetch_optional(&mut *tx)
        .await?;
        if !matches!(row, Some((true, a, r)) if a != "observe" && i64::from(r) == revision) {
            return refuse(
                "conflict",
                "Companion authority changed; inspect current settings before dispatch",
            );
        }
    }
    Ok(tx)
}

/// The goal's state and revision, locked.
async fn lock_goal(tx: &mut Tx, s: &Scope, id: &str) -> R<(String, i64)> {
    let row: Option<(String, i32)> = sqlx::query_as(
        "SELECT state, revision FROM companion_goals
         WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid FOR UPDATE",
    )
    .bind(id)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .fetch_optional(&mut **tx)
    .await?;
    match row {
        Some((state, revision)) => Ok((state, i64::from(revision))),
        None => refuse("not_found", "Companion goal not found"),
    }
}

fn ended(state: &str) -> bool {
    matches!(state, "completed" | "cancelled")
}

/// A personal chat's status, locked.
async fn session_status(tx: &mut Tx, s: &Scope, id: &str) -> R<String> {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT status::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid
           AND workspace_id = $3::uuid AND kind = 'chat' AND group_channel_id IS NULL FOR UPDATE",
    )
    .bind(id)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .fetch_optional(&mut **tx)
    .await?;
    match row {
        Some(status) => Ok(status),
        None => refuse("not_found", "Personal session not found in this workspace"),
    }
}

/// Is `session` actively owned by `goal` (a whole-session `owner` link)?
async fn owns(tx: &mut Tx, goal: &str, session: &str) -> R<bool> {
    let owner: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM companion_session_links WHERE goal_id = $1::uuid AND session_id = $2::uuid
           AND active = true AND ownership = 'owner' LIMIT 1",
    )
    .bind(goal)
    .bind(session)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(owner.is_some())
}

/// The goal's incident, locked, as the raw row (`snake_case` keys).
async fn lock_incident(tx: &mut Tx, goal: &str, id: &str) -> R<Option<Value>> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT to_jsonb(i)::text FROM companion_incidents i
         WHERE i.id = $1::uuid AND i.goal_id = $2::uuid FOR UPDATE",
    )
    .bind(id)
    .bind(goal)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(found.and_then(|t| serde_json::from_str(&t).ok()))
}

fn parse(t: &str) -> R<Value> {
    serde_json::from_str(t)
        .map(drizzle)
        .map_err(|e| Error::Refused("internal", e.to_string()))
}

/// One of the goal's incidents by id, however old (`list` stops at 30).
pub(crate) async fn get(db: &PgPool, s: &Scope, goal: &str, id: &str) -> R<Option<Value>> {
    let mut tx = begin(db, s, None).await?;
    lock_goal(&mut tx, s, goal).await?;
    let row: Option<String> = sqlx::query_scalar(
        "SELECT to_jsonb(i)::text FROM companion_incidents i WHERE i.goal_id = $1::uuid AND i.id = $2::uuid",
    )
    .bind(goal)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    row.as_deref().map(parse).transpose()
}

/// `detectIncident`: persist the one incident a session's current persisted
/// sources show (`None`: no persisted blocker). Reports never grant repair
/// authority.
#[allow(clippy::too_many_lines)] // one transaction, as Node's
pub(crate) async fn detect(
    db: &PgPool,
    s: &Scope,
    goal: &str,
    session: &str,
    authority: Authority<'_>,
) -> R<Option<Value>> {
    let mut tx = begin(db, s, authority).await?;
    let (state, _) = lock_goal(&mut tx, s, goal).await?;
    let status = session_status(&mut tx, s, session).await?;
    if ended(&state) || state == "paused" || status == "paused" {
        return refuse("conflict", "Respect the owner pause");
    }
    if !owns_any(&mut tx, goal, session).await? {
        return refuse("not_found", "Execution is no longer supervised");
    }
    let uncertain: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM companion_actions WHERE goal_id = $1::uuid AND session_id = $2::uuid
           AND status = 'unknown' LIMIT 1",
    )
    .bind(goal)
    .bind(session)
    .fetch_optional(&mut *tx)
    .await?;
    let worker: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, status::text, error FROM agents WHERE session_id = $1::uuid AND user_id = $2
           AND workspace_id = $3::uuid AND coalesce(metadata->>'companionBriefing', 'false') <> 'true'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(session)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .fetch_optional(&mut *tx)
    .await?;
    if worker.as_ref().is_some_and(|w| w.1 == "running") {
        return Ok(None);
    }
    let latest: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, status::text, summary FROM pipelines WHERE session_id = $1::uuid
           AND user_id = $2::uuid AND workspace_id = $3::uuid ORDER BY created_at DESC LIMIT 1",
    )
    .bind(session)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .fetch_optional(&mut *tx)
    .await?;
    let run = latest
        .as_ref()
        .filter(|r| matches!(r.1.as_str(), "paused" | "failed" | "awaiting_approval"));
    if uncertain.is_none() {
        if latest
            .as_ref()
            .is_some_and(|r| matches!(r.1.as_str(), "running" | "completed"))
        {
            return Ok(None);
        }
        if run.is_none()
            && !worker
                .as_ref()
                .is_some_and(|w| matches!(w.1.as_str(), "failed" | "stopped"))
        {
            return Ok(None);
        }
    }
    let summary = if uncertain.is_some() {
        "Execution receipt interrupted; inspect effects before any retry.".to_owned()
    } else {
        let full = run
            .and_then(|r| r.2.clone())
            .filter(|t| !t.is_empty())
            .or_else(|| {
                worker
                    .as_ref()
                    .and_then(|w| w.2.clone())
                    .filter(|t| !t.is_empty())
            })
            .unwrap_or_else(|| {
                let status = run.map_or_else(|| worker.as_ref().map(|w| &w.1), |r| Some(&r.1));
                format!(
                    "Execution {}; inspect current history.",
                    status.map_or("undefined", String::as_str)
                )
            });
        full[..js::utf16_to_byte(&full, 2000)].to_owned()
    };
    let category = octipus_tools::companion::classify_blocker(&summary);
    let source_id = uncertain
        .clone()
        .or_else(|| run.map(|r| r.0.clone()))
        .or_else(|| worker.as_ref().map(|w| w.0.clone()))
        .unwrap_or_default();
    // A pipeline may fail again after recovery: its latest running
    // observation identifies the attempt, independently of diagnostic text.
    let transition: Option<i64> = match run {
        Some(r) => {
            sqlx::query_scalar(
                "SELECT seq FROM companion_events WHERE goal_id = $1::uuid AND source_id = $2
                   AND kind = 'pipelines' AND state = 'running' ORDER BY seq DESC LIMIT 1",
            )
            .bind(goal)
            .bind(&r.0)
            .fetch_optional(&mut *tx)
            .await?
        }
        None => None,
    };
    let prefix = format!("execution:{source_id}:");
    let fingerprint = if uncertain.is_some() {
        sha(&format!("{source_id}:unknown_outcome"))
    } else {
        format!("{prefix}{}", transition.unwrap_or(0))
    };
    let previous: Vec<String> = sqlx::query_scalar(
        "SELECT to_jsonb(i)::text FROM companion_incidents i WHERE i.goal_id = $1::uuid
           AND i.session_id = $2::uuid ORDER BY i.created_at DESC, i.id DESC",
    )
    .bind(goal)
    .bind(session)
    .fetch_all(&mut *tx)
    .await?;
    let previous: Vec<Value> = previous
        .iter()
        .filter_map(|t| serde_json::from_str(t).ok())
        .collect();
    if let Some(known) = previous
        .iter()
        .find(|r| text(r, "fingerprint") == fingerprint)
    {
        return Ok(Some(drizzle(known.clone())));
    }
    // Migrate category-based identities once. Classification is a hint, not
    // a new incident; don't revive an older legacy duplicate after migration.
    if uncertain.is_none()
        && !previous
            .iter()
            .any(|r| text(r, "fingerprint").starts_with(&prefix))
    {
        let legacy = previous.iter().find(|r| {
            text(r, "fingerprint") == sha(&format!("{source_id}:{}", text(r, "category")))
        });
        if let Some(legacy) = legacy {
            let revived = match transition {
                Some(seq) if text(legacy, "state") == "resolved" => {
                    sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT 1 FROM companion_events e, companion_incidents i
                           WHERE e.seq = $1 AND i.id = $2::uuid AND e.created_at > i.updated_at)",
                    )
                    .bind(seq)
                    .bind(text(legacy, "id"))
                    .fetch_one(&mut *tx)
                    .await?
                }
                _ => false,
            };
            if !revived {
                let t: String = sqlx::query_scalar(
                    "UPDATE companion_incidents i SET fingerprint = $2 WHERE i.id = $1::uuid
                     RETURNING to_jsonb(i)::text",
                )
                .bind(text(legacy, "id"))
                .bind(&fingerprint)
                .fetch_one(&mut *tx)
                .await?;
                tx.commit().await?;
                return parse(&t).map(Some);
            }
        }
    }
    let inserted: Option<String> = sqlx::query_scalar(
        "INSERT INTO companion_incidents AS i (goal_id, session_id, category, summary, fingerprint)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5) ON CONFLICT DO NOTHING RETURNING to_jsonb(i)::text",
    )
    .bind(goal)
    .bind(session)
    .bind(category)
    .bind(&summary)
    .bind(&fingerprint)
    .fetch_optional(&mut *tx)
    .await?;
    let t = match inserted {
        Some(t) => t,
        None => {
            sqlx::query_scalar(
                "SELECT to_jsonb(i)::text FROM companion_incidents i WHERE i.goal_id = $1::uuid
                   AND i.session_id = $2::uuid AND i.fingerprint = $3",
            )
            .bind(goal)
            .bind(session)
            .bind(&fingerprint)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    tx.commit().await?;
    parse(&t).map(Some)
}

/// An active link of any ownership (`detectIncident`'s `link`).
async fn owns_any(tx: &mut Tx, goal: &str, session: &str) -> R<bool> {
    let link: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM companion_session_links WHERE goal_id = $1::uuid AND session_id = $2::uuid
           AND active = true LIMIT 1",
    )
    .bind(goal)
    .bind(session)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(link.is_some())
}

/// `reopenIncident`: the owner allows exactly one more strategy of an
/// escalated incident. Never dispatches, grants shell access or marks
/// recovery verified. A repeat of the same owner turn returns the same row.
pub(crate) async fn reopen(
    db: &PgPool,
    s: &Scope,
    goal: &str,
    incident_id: &str,
    expected_revision: i64,
    owner_turn: Option<&str>,
    authority: Authority<'_>,
) -> R<Value> {
    if authority.is_some() {
        return refuse(
            "conflict",
            "Only an explicit owner decision can extend repair attempts",
        );
    }
    let mut tx = begin(db, s, None).await?;
    let (state, goal_revision) = lock_goal(&mut tx, s, goal).await?;
    if ended(&state) || state == "paused" {
        return refuse("conflict", "Supervision is not active");
    }
    let incident = lock_incident(&mut tx, goal, incident_id).await?;
    let approvals = incident
        .as_ref()
        .and_then(|i| i["attempt_approvals"].as_array().cloned())
        .unwrap_or_default();
    if let (Some(turn), Some(i)) = (owner_turn, &incident)
        && approvals.iter().any(|a| a["ownerTurnId"] == turn)
    {
        return Ok(drizzle(i.clone()));
    }
    let Some(incident) = incident.filter(|i| {
        i["revision"].as_i64() == Some(expected_revision)
            && text(i, "state") == "escalated"
            && i["attempt_allowance"].as_i64().unwrap_or_default() < 1000
    }) else {
        return refuse(
            "conflict",
            "Incident changed or is not ready for another strategy",
        );
    };
    let session = text(&incident, "session_id");
    if session_status(&mut tx, s, &session).await? != "active" {
        return refuse("conflict", "Explicitly continue the paused execution first");
    }
    if !owns(&mut tx, goal, &session).await? {
        return refuse("conflict", "Recovery ownership has ended");
    }
    let mut approval = Map::from_iter([
        ("userId".to_owned(), json!(s.user_id)),
        ("at".to_owned(), json!(now_iso())),
        ("additionalStrategies".to_owned(), json!(1)),
    ]);
    if let Some(turn) = owner_turn {
        approval.insert("ownerTurnId".into(), json!(turn));
    }
    let mut approvals = approvals;
    approvals.push(Value::Object(approval));
    let t: String = sqlx::query_scalar(
        "UPDATE companion_incidents i SET state = 'observed', attempt_limit = $2,
           attempt_allowance = i.attempt_allowance + 1, attempt_approvals = $3::jsonb,
           revision = i.revision + 1, updated_at = now()
         WHERE i.id = $1::uuid RETURNING to_jsonb(i)::text",
    )
    .bind(incident_id)
    .bind(i32::try_from(strategies(&incident).len() + 1).unwrap_or(i32::MAX))
    .bind(Value::Array(approvals).to_string())
    .fetch_one(&mut *tx)
    .await?;
    set_goal(&mut tx, s, goal, "active", goal_revision).await?;
    tx.commit().await?;
    parse(&t)
}

async fn set_goal(tx: &mut Tx, s: &Scope, goal: &str, state: &str, revision: i64) -> R<()> {
    sqlx::query(
        "UPDATE companion_goals SET state = $4, revision = $5, updated_at = now()
         WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid",
    )
    .bind(goal)
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .bind(state)
    .bind(i32::try_from(revision + 1).unwrap_or(i32::MAX))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// `beginVerification`: `repairing` (with a recorded strategy) → `verifying`.
pub(crate) async fn begin_verification(
    db: &PgPool,
    s: &Scope,
    goal: &str,
    incident_id: &str,
    authority: Authority<'_>,
) -> R<Value> {
    let mut tx = begin(db, s, authority).await?;
    let (state, _) = lock_goal(&mut tx, s, goal).await?;
    if ended(&state) || state == "paused" {
        return refuse("conflict", "Supervision is not active");
    }
    let incident = lock_incident(&mut tx, goal, incident_id)
        .await?
        .filter(|i| text(i, "state") == "repairing" && !strategies(i).is_empty());
    let Some(incident) = incident else {
        return refuse(
            "conflict",
            "Record an available repair/inspection strategy before verification",
        );
    };
    if session_status(&mut tx, s, &text(&incident, "session_id")).await? != "active" {
        return refuse("conflict", "The owner paused this execution");
    }
    let t: String = sqlx::query_scalar(
        "UPDATE companion_incidents i SET state = 'verifying', revision = i.revision + 1,
           updated_at = now() WHERE i.id = $1::uuid RETURNING to_jsonb(i)::text",
    )
    .bind(incident_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    parse(&t)
}

/// What `advanceIncident` is given: exactly one of the two.
#[derive(Clone, Copy)]
pub(crate) enum Step<'a> {
    Strategy(&'a str),
    Evidence(&'a str),
}

/// `advanceIncident`: record one distinct strategy (a repeated or exhausted
/// one escalates, once) or resolve with fresh passing evidence.
#[allow(clippy::too_many_lines)] // one transaction, as Node's
pub(crate) async fn advance(
    db: &PgPool,
    s: &Scope,
    goal: &str,
    incident_id: &str,
    expected_revision: i64,
    step: Step<'_>,
    authority: Authority<'_>,
) -> R<Value> {
    let mut tx = begin(db, s, authority).await?;
    let (state, goal_revision) = lock_goal(&mut tx, s, goal).await?;
    if ended(&state) || state == "paused" {
        return refuse("conflict", "Supervision is not active");
    }
    let Some(incident) = lock_incident(&mut tx, goal, incident_id).await? else {
        return refuse("not_found", "Incident not found");
    };
    if incident["revision"].as_i64() != Some(expected_revision)
        || matches!(text(&incident, "state").as_str(), "resolved" | "escalated")
    {
        return refuse("conflict", "Incident changed or has ended");
    }
    let session = text(&incident, "session_id");
    if session_status(&mut tx, s, &session).await? != "active" {
        return refuse("conflict", "The owner paused this execution");
    }
    if !owns(&mut tx, goal, &session).await? {
        return refuse(
            "conflict",
            "Incident recovery requires current execution ownership",
        );
    }
    let strategy = match step {
        Step::Evidence(evidence) => return resolve(tx, goal, &incident, evidence).await,
        Step::Strategy(strategy) => strategy.trim(),
    };
    if strategy.is_empty() || js::utf16_len(strategy) > 2000 {
        return refuse(
            "conflict",
            "Describe one materially different repair strategy",
        );
    }
    let options: Option<String> = sqlx::query_scalar(
        "SELECT options::text FROM companion_settings WHERE user_id = $1::uuid AND workspace_id = $2::uuid",
    )
    .bind(&s.user_id)
    .bind(&s.workspace_id)
    .fetch_optional(&mut *tx)
    .await?;
    // `maxRepairAttempts`: 1 to 5, default 2.
    let configured = options
        .and_then(|o| serde_json::from_str::<Value>(&o).ok())
        .and_then(|o| o["maxRepairAttempts"].as_u64())
        .filter(|n| (1..=5).contains(n))
        .unwrap_or(2);
    let limit = incident["attempt_limit"].as_u64().unwrap_or(configured);
    let mut recorded = strategies(&incident);
    let repeated = recorded
        .iter()
        .any(|r| r.trim().to_lowercase() == strategy.to_lowercase());
    let exhausted = repeated || recorded.len() as u64 >= limit;
    if exhausted {
        set_goal(&mut tx, s, goal, "needs_decision", goal_revision).await?;
    } else {
        recorded.push(strategy.to_owned());
    }
    let t: String = sqlx::query_scalar(
        "UPDATE companion_incidents i SET state = $2, strategies = $3::jsonb,
           revision = i.revision + 1, updated_at = now() WHERE i.id = $1::uuid
         RETURNING to_jsonb(i)::text",
    )
    .bind(incident_id)
    .bind(if exhausted { "escalated" } else { "repairing" })
    .bind(json!(recorded).to_string())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    parse(&t)
}

/// Resolve with `evidence`: a fresh passing check in the affected session
/// with `checkScope = incident:<id>`, not superseded by a later failure; an
/// unknown outcome also needs the inspected receipt's outcome.
async fn resolve(mut tx: Tx, goal: &str, incident: &Value, evidence: &str) -> R<Value> {
    let (id, session) = (text(incident, "id"), text(incident, "session_id"));
    let scope = format!("incident:{id}");
    #[allow(clippy::type_complexity)] // one row of four columns, read once
    let found: Option<(bool, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT e.created_at > i.created_at, e.detail->>'checkScope', e.detail->>'actionOutcome',
                e.detail->>'actionId'
         FROM verification_evidence e, companion_incidents i
         WHERE e.id = $1::uuid AND e.session_id = $2::uuid AND e.passed AND i.id = $3::uuid",
    )
    .bind(evidence)
    .bind(&session)
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((true, Some(checked), outcome, action)) = found else {
        return refuse(
            "invalid_evidence",
            "A fresh passing check in the affected runtime must reference this incident checkScope",
        );
    };
    if checked != scope {
        return refuse(
            "invalid_evidence",
            "A fresh passing check in the affected runtime must reference this incident checkScope",
        );
    }
    let later: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM verification_evidence WHERE session_id = $1::uuid AND detail->>'checkScope' = $2
           AND created_at >= (SELECT created_at FROM verification_evidence WHERE id = $3::uuid)
           AND passed = false LIMIT 1",
    )
    .bind(&session)
    .bind(&scope)
    .bind(evidence)
    .fetch_optional(&mut *tx)
    .await?;
    if later.is_some() {
        return refuse(
            "invalid_evidence",
            "A later failing verification supersedes this pass",
        );
    }
    if text(incident, "category") == "unknown_outcome" {
        let present = match outcome.as_deref() {
            Some("verified_present") => true,
            Some("verified_absent") => false,
            _ => {
                return refuse(
                    "invalid_evidence",
                    "Inspect external effects and record actionOutcome verified_present or verified_absent",
                );
            }
        };
        let action = action.unwrap_or_else(|| "undefined".into());
        if sha(&format!("{action}:unknown_outcome")) != text(incident, "fingerprint") {
            return refuse(
                "invalid_evidence",
                "Verification must inspect this exact uncertain receipt",
            );
        }
        let reconciled = sqlx::query(
            "UPDATE companion_actions SET status = $4, result = $5, updated_at = now()
             WHERE goal_id = $1::uuid AND session_id = $2::uuid AND status = 'unknown' AND id = $3::uuid
",
        )
        .bind(goal)
        .bind(&session)
        .bind(if is_uuid(&action) {
            action
        } else {
            "00000000-0000-0000-0000-000000000000".into()
        })
        .bind(if present { "completed" } else { "cancelled" })
        .bind(format!(
            "Outcome reconciled by verification {evidence}; no replay performed."
        ))
        .execute(&mut *tx)
        .await?;
        if reconciled.rows_affected() == 0 {
            return refuse("conflict", "The uncertain receipt changed; inspect again");
        }
    }
    let t: String = sqlx::query_scalar(
        "UPDATE companion_incidents i SET state = 'resolved', evidence_id = $2::uuid,
           revision = i.revision + 1, updated_at = now() WHERE i.id = $1::uuid
         RETURNING to_jsonb(i)::text",
    )
    .bind(&id)
    .bind(evidence)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    parse(&t)
}
