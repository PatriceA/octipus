//! Session briefings (`requestBriefing`, `markBriefingStart`, `briefingKey`
//! of the supervision repository): a briefing is a `request_briefing` row in
//! `companion_actions`, run by the dispatcher as a read-only internal turn in
//! the adopted session. Package C.
//!
//! A saved (completed) briefing is reused for the conversation's lifetime
//! unless `refresh` asks for a replacement; Node never applies
//! `COMPANION_BRIEFING_MAX_AGE_MS` to the reuse, nor does this.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};

use octipus_agent::companion_prompt::BRIEFING_REQUEST;

/// What a supervisor turn's briefing request is bound to.
pub(crate) struct Authority {
    pub settings_id: String,
    pub revision: i64,
}

/// `fail(...)`'s message, or a database error.
pub(crate) type Outcome = Result<Result<Value, String>, sqlx::Error>;

#[allow(clippy::unnecessary_wraps)] // the early-return shape of `Outcome`
fn refuse(m: &str) -> Outcome {
    Ok(Err(m.to_owned()))
}

/// The receipt the tool answers with (the action's `to_jsonb`, camel-cased).
const ROW: &str = "jsonb_build_object('id', a.id, 'goalId', a.goal_id, 'sessionId', a.session_id, 'requestKey', a.request_key,
  'kind', a.kind, 'status', a.status, 'result', a.result, 'generation', a.generation)::text FROM companion_actions a";

const GENERATION: &str = "coalesce(context->>'conversationGeneration', context->>'clearedAt', '')";

/// `briefingKey`: what the source session looked like when the briefing was
/// asked (its generation, work plan and the owner's latest message).
pub(crate) async fn context_key(
    conn: &mut PgConnection,
    session: &str,
) -> Result<String, sqlx::Error> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM messages
          WHERE session_id = $1::uuid AND role = 'user' AND coalesce(metadata->>'trigger', 'user') = 'user'
            AND content NOT LIKE 'SESSION BRIEFING%'
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(session)
    .fetch_optional(&mut *conn)
    .await?;
    let (generation, plan): (String, Option<String>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {GENERATION}, (metadata->'workPlan'->'current')::text FROM sessions WHERE id = $1::uuid"
    )))
    .bind(session)
    .fetch_one(&mut *conn)
    .await?;
    let contract = plan
        .and_then(|p| serde_json::from_str::<Value>(&p).ok())
        .filter(Value::is_object)
        .map(|p| {
            let steps: Vec<Value> = p["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| json!({ "id": s["id"], "title": s["title"] }))
                .collect();
            json!({ "goal": p["goal"], "details": p["details"], "steps": steps })
        });
    let key = json!({ "generation": generation, "contract": contract, "owner": owner });
    Ok(Sha256::digest(key.to_string().as_bytes())
        .iter()
        .fold(String::new(), |mut s, b| {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
            s
        }))
}

/// `markBriefingStart`: record the context the running briefing read.
/// `false`: the briefing is no longer running (the turn must not start).
pub(crate) async fn mark_start(
    db: &PgPool,
    goal: &str,
    action: &str,
    token: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let session: Option<String> = sqlx::query_scalar(
        "SELECT session_id::text FROM companion_actions
          WHERE id = $1::uuid AND goal_id = $2::uuid AND kind = 'request_briefing'
            AND status = 'running' AND lease_token = $3::uuid FOR UPDATE",
    )
    .bind(action)
    .bind(goal)
    .bind(token)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(session) = session else {
        return Ok(false);
    };
    let key = context_key(&mut tx, &session).await?;
    sqlx::query("UPDATE companion_actions SET briefing_context_key = $2 WHERE id = $1::uuid")
        .bind(action)
        .bind(key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// `requestBriefing`: queue one read-only briefing of an adopted session, or
/// answer with the one already queued, running, unknown or saved.
///
/// # Errors
/// A failed query. A refusal is `Ok(Err(message))`.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)] // one transaction, as Node's; Node's argument list
pub(crate) async fn request(
    db: &PgPool,
    user: &str,
    workspace: &str,
    goal: &str,
    session: &str,
    request_key: &str,
    refresh: bool,
    authority: Option<&Authority>,
) -> Outcome {
    let mut tx = db.begin().await?;
    // `assertScope` and `assertAuthority` (companion_repo/incidents.rs `begin`).
    let scope: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM workspaces w JOIN users u ON u.id = w.user_id
         WHERE w.id = $1::uuid AND w.user_id = $2::uuid AND w.kind = 'personal'
           AND w.archived_at IS NULL AND u.is_active = true AND u.kind = 'local' FOR SHARE",
    )
    .bind(workspace)
    .bind(user)
    .fetch_optional(&mut *tx)
    .await?;
    if scope.is_none() {
        return refuse("Companion supervision requires your active personal workspace");
    }
    if let Some(a) = authority {
        let row: Option<(bool, String, i32)> = sqlx::query_as(
            "SELECT enabled, autonomy, revision FROM companion_settings
             WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid FOR SHARE",
        )
        .bind(&a.settings_id)
        .bind(user)
        .bind(workspace)
        .fetch_optional(&mut *tx)
        .await?;
        if !matches!(row, Some((true, m, r)) if m != "observe" && i64::from(r) == a.revision) {
            return refuse("Companion authority changed; inspect current settings before dispatch");
        }
    }
    let found: Option<(String, i32, String)> = sqlx::query_as(
        "SELECT state, protection_level, flow_label::text FROM companion_goals
          WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid FOR UPDATE",
    )
    .bind(goal)
    .bind(user)
    .bind(workspace)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((state, goal_level, goal_label)) = found else {
        return refuse("Companion goal not found");
    };
    let source: Option<(String, i32, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT status::text, coalesce(protection_level, 1), coalesce(flow_label, '{{}}'::jsonb)::text, {GENERATION}
           FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid
            AND kind = 'chat' AND group_channel_id IS NULL FOR UPDATE"
    )))
    .bind(session)
    .bind(user)
    .bind(workspace)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, source_level, source_label, generation)) = source else {
        return refuse("Personal session not found in this workspace");
    };
    let settings: Option<(bool, String)> = sqlx::query_as(
        "SELECT enabled, model_name FROM companion_settings WHERE user_id = $1::uuid AND workspace_id = $2::uuid",
    )
    .bind(user)
    .bind(workspace)
    .fetch_optional(&mut *tx)
    .await?;
    if !settings.is_some_and(|(enabled, model)| enabled && !model.trim().is_empty()) {
        return refuse(
            "Configure and enable an API/local Companion model before requesting a read-only briefing",
        );
    }
    if matches!(state.as_str(), "completed" | "cancelled" | "paused") || status != "active" {
        return refuse("Respect the owner pause before requesting a briefing");
    }
    let link: Option<String> = sqlx::query_scalar(
        "SELECT origin FROM companion_session_links
          WHERE goal_id = $1::uuid AND session_id = $2::uuid AND active AND ownership = 'owner' AND pipeline_id IS NULL",
    )
    .bind(goal)
    .bind(session)
    .fetch_optional(&mut *tx)
    .await?;
    match link.as_deref() {
        None => return refuse("An owned whole-session link is required"),
        Some("created") => {
            return refuse(
                "Companion created this session and already has its starting context. Read its saved work instead of requesting an introductory briefing.",
            );
        }
        Some(_) => {}
    }
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT kind, session_id::text FROM companion_actions WHERE goal_id = $1::uuid AND request_key = $2::uuid",
    )
    .bind(goal)
    .bind(request_key)
    .fetch_optional(&mut *tx)
    .await?;
    let answer = |sql: String| {
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
            .bind(goal.to_owned())
            .bind(session.to_owned())
            .bind(generation.clone())
    };
    let parse = |t: String| serde_json::from_str::<Value>(&t).map_or(Value::Null, |v| v);
    if let Some((kind, on)) = existing {
        if kind != "request_briefing" || on != session {
            return refuse("Request key belongs to another action");
        }
        let t = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT {ROW} WHERE a.goal_id = $1::uuid AND a.request_key = $2::uuid"
        )))
        .bind(goal)
        .bind(request_key)
        .fetch_one(&mut *tx)
        .await?;
        return Ok(Ok(parse(t)));
    }
    let pending = answer(format!(
        "SELECT {ROW} WHERE a.goal_id = $1::uuid AND a.session_id = $2::uuid AND a.kind = 'request_briefing'
           AND a.generation = $3 AND a.status IN ('queued','running','unknown') LIMIT 1"
    ))
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(t) = pending {
        return Ok(Ok(parse(t)));
    }
    if !refresh {
        let cached = answer(format!(
            "SELECT {ROW} WHERE a.goal_id = $1::uuid AND a.session_id = $2::uuid AND a.kind = 'request_briefing'
               AND a.status = 'completed' AND a.generation = $3 ORDER BY a.updated_at DESC LIMIT 1"
        ))
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(t) = cached {
            return Ok(Ok(parse(t)));
        }
    }
    let key = context_key(&mut tx, session).await?;
    let message = format!(
        "{BRIEFING_REQUEST}\nGoal ID: {goal}\nProject session ID: {session}\nIf history is clipped, use companion__read_report with these IDs to read the full earlier architecture report, paging until continuation is null."
    );
    let mut label: Value = serde_json::from_str(&goal_label).unwrap_or(json!({}));
    if let (Some(into), Ok(Value::Object(from))) = (
        label.as_object_mut(),
        serde_json::from_str::<Value>(&source_label),
    ) {
        into.extend(from);
    }
    let id = sqlx::query_scalar::<_, String>(
        "INSERT INTO companion_actions (goal_id, session_id, request_key, kind, message, briefing_context_key, generation,
           authority_settings_id, authority_revision, protection_level, flow_label)
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'request_briefing', $4, $5, $6, $7::uuid, $8, $9, $10::jsonb)
         RETURNING id::text",
    )
    .bind(goal)
    .bind(session)
    .bind(request_key)
    .bind(message)
    .bind(key)
    .bind(&generation)
    .bind(authority.map(|a| a.settings_id.as_str()))
    .bind(authority.map(|a| i32::try_from(a.revision).unwrap_or(i32::MAX)))
    .bind(goal_level.max(source_level))
    .bind(label.to_string())
    .fetch_one(&mut *tx)
    .await?;
    let receipt = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW} WHERE a.id = $1::uuid"
    )))
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok(parse(receipt)))
}
