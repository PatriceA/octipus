//! Resume a monitor in its own conversation, under the session turn queue.

use std::{sync::Arc, time::Duration};

use octipus_agent::{hub::NewEvent, neutralize_delimiters, root_turn::TurnOutcome, wrap_untrusted};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    AppState, agent_host, monitor_events, monitor_probe, monitor_sample, monitors,
    routes::channels::{delivery, inbound, registry::Outbound},
};

#[derive(sqlx::FromRow)]
struct Target {
    channel_type: String,
    channel_id: String,
    thread_id: Option<String>,
    group_channel: bool,
}

async fn target(db: &PgPool, row: &monitors::Monitor, status: &str) -> Result<Target, String> {
    sqlx::query_as(
        "SELECT s.channel_type::text, s.channel_id, s.thread_id,
                s.group_channel_id IS NOT NULL AS group_channel
         FROM monitors m JOIN sessions s ON s.id = m.session_id
         JOIN users u ON u.id = s.user_id
         WHERE m.id = $1::uuid AND m.lease_token = $2::uuid AND m.lease_until > now()
           AND m.status = $3 AND s.id = $4::uuid AND m.user_id = s.user_id
           AND s.user_id = $5::uuid AND s.kind = 'chat' AND s.status = 'active' AND u.is_active
           AND coalesce(s.context->>'conversationGeneration', s.context->>'clearedAt', '') = $6
           AND (s.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces w
                WHERE w.id = s.workspace_id AND w.user_id = s.user_id AND w.kind = 'personal'
                  AND w.archived_at IS NULL))",
    )
    .bind(&row.id)
    .bind(&row.lease_token)
    .bind(status)
    .bind(&row.session_id)
    .bind(&row.user_id)
    .bind(&row.generation)
    .fetch_optional(db)
    .await
    .map_err(|error| error.to_string())?
    .ok_or_else(|| {
        "The monitor no longer belongs to an active personal conversation or lost its lease".into()
    })
}

fn wake_message(row: &monitors::Monitor, current: &Value) -> String {
    let observation = json!({
        "monitor": row.name,
        (if probe_failed(row) {"failure"} else {"matched"}): row.observation,
        "current": current,
    });
    let observed = wrap_untrusted("monitor observation", &observation.to_string());
    if probe_failed(row) {
        return format!(
            "Monitor wake-up ({}). Repeated identical checks failed. The condition was not confirmed. Report the error and diagnose the monitor. Do not execute its saved continuation.\n\n{observed}",
            row.id,
        );
    }
    let continuation = neutralize_delimiters(&row.continuation);
    format!(
        "Monitor wake-up ({}).\nSaved continuation: {continuation}\n\nCheck the current state before further action. \
         Continue only within the original task authorization.\n\n{observed}",
        row.id,
    )
}

fn probe_failed(row: &monitors::Monitor) -> bool {
    row.observation
        .as_ref()
        .is_some_and(|o| o["reason"] == "probe_error")
}

/// The turn failed only because no model is configured (the error reply
/// ends with the reason, `turn_failed`'s "I encountered an error …: {e}").
fn no_model(outcome: Option<TurnOutcome>, response: &str) -> bool {
    outcome != Some(TurnOutcome::Success) && response.ends_with(agent_host::NO_DEFAULT_MODEL)
}

/// What the user reads when no model can run the wake.
fn notice(row: &monitors::Monitor) -> String {
    if probe_failed(row) {
        return format!(
            "Monitor \"{}\" stopped after repeated check failures. The condition was not confirmed and the follow-up did not run. {}",
            row.name,
            row.last_error.as_deref().unwrap_or_default()
        );
    }
    let observed = row
        .observation
        .as_ref()
        .filter(|v| !v.is_null())
        .map(|v| {
            format!(
                "\nObserved: {}",
                v.to_string().chars().take(500).collect::<String>()
            )
        })
        .unwrap_or_default();
    format!(
        "Monitor \"{}\" fired.{observed}\nSaved follow-up: {}\n\nThe follow-up was not run: no model is configured. Reply here to continue.",
        row.name, row.continuation
    )
}

/// Stored like `create_message` with a generation: only into the
/// conversation the monitor belongs to, stamped with it.
async fn post_notice(db: &PgPool, row: &monitors::Monitor, text: &str) -> Result<(), String> {
    let meta = json!({"monitorNotice": row.id, "sessionGeneration": row.generation});
    let stored = sqlx::query(
        "WITH s AS (SELECT id FROM sessions WHERE id = $1::uuid
                      AND coalesce(context->>'conversationGeneration', context->>'clearedAt', '') = $4
                      FOR UPDATE),
              m AS (INSERT INTO messages (session_id, role, content, metadata)
                    SELECT id, 'assistant', $2, $3::jsonb FROM s)
         UPDATE sessions SET message_count = message_count + 1, updated_at = now()
          WHERE id IN (SELECT id FROM s)",
    )
    .bind(&row.session_id)
    .bind(octipus_agent::text::storable(text).as_ref())
    .bind(octipus_agent::text::storable_json(&meta))
    .bind(&row.generation)
    .execute(db)
    .await
    .map_err(|error| error.to_string())?;
    if stored.rows_affected() == 0 {
        return Err("The conversation was cleared before the monitor notice".into());
    }
    Ok(())
}

async fn refresh(state: &Arc<AppState>, row: &monitors::Monitor) -> Value {
    let now = chrono::Utc::now();
    let source = match row.source["kind"].as_str() {
        Some("tool" | "browser") => &row.source,
        Some("event") if row.source["fallback"].is_object() => &row.source["fallback"],
        _ => return json!({"at": now, "unavailable": true, "reason": "No current-state probe"}),
    };
    let path = source["condition"]["path"].as_str().unwrap_or_default();
    let duration = Duration::from_secs(
        u64::try_from(row.interval_seconds / 2)
            .unwrap_or(5)
            .clamp(1, 10),
    );
    let observed = match tokio::time::timeout(duration, monitor_probe::observe(state, row)).await {
        Ok(Ok(value)) => value,
        Ok(Err(_)) => {
            return json!({"at": now, "unavailable": true, "reason": "The current-state probe failed"});
        }
        Err(_) => {
            return json!({"at": now, "unavailable": true, "reason": "The current-state probe timed out"});
        }
    };
    if crate::cron::truthy(observed.get("error")) || observed["success"] == Value::Bool(false) {
        return json!({"at": now, "unavailable": true, "reason": "The current-state probe failed"});
    }
    match monitor_events::field(Some(&observed), path) {
        Some(value) => match monitor_sample::evaluate(&source["condition"], value, None) {
            Ok((preview, _)) if source["condition"]["operator"] == "changed" => {
                json!({"at": now, "value": preview})
            }
            Ok((preview, matched)) => json!({"at": now, "value": preview, "conditionMet":matched}),
            Err(reason) => json!({"at": now, "unavailable": true, "reason": reason}),
        },
        None => {
            json!({"at": now, "unavailable": true, "reason": "The selected current value was missing"})
        }
    }
}

/// Deliver once while the scheduler owns the wake's lease. A partial failure
/// remains reviewable. The model turn and external send are never replayed.
pub(crate) async fn deliver(state: &Arc<AppState>, row: &monitors::Monitor) -> Result<(), String> {
    let db = state.db().map_err(|error| error.to_string())?;
    let host = state
        .agents
        .get()
        .ok_or("The agent runtime is not running")?;
    let result = Box::pin(host.service.handle_monitor(
        &row.session_id,
        &row.user_id,
        &row.generation,
        async {
            let destination = target(db, row, "ready").await?;
            let current = if destination.group_channel {
                None
            } else if probe_failed(row) {
                Some(json!({"unavailable": true, "reason": "Repeated probe failures"}))
            } else {
                Some(refresh(state, row).await)
            };
            if !monitors::begin_delivery(state, row).await? {
                return Err(
                    "The monitor wake was cancelled or lost its lease before delivery".into(),
                );
            }
            let current =
                current.ok_or("A group conversation monitor needs shared-audience turn support")?;
            if target(db, row, "delivering").await?.group_channel {
                return Err("The conversation now belongs to a group channel".into());
            }
            Ok(wake_message(row, &current))
        },
    ))
    .await?;
    let destination = target(db, row, "delivering").await?;
    if destination.group_channel {
        return Err("The conversation now belongs to a group channel".into());
    }
    // No model is configured: the monitor still reports, as a plain notice.
    let no_model = no_model(result.outcome, &result.response);
    let (event, text) = if no_model {
        let text = notice(row);
        post_notice(db, row, &text).await?;
        let event = json!({"response": text, "sessionId": row.session_id, "outcome": "success",
                           "classification": result.classification.to_json()});
        (event, text)
    } else {
        (result.to_json(), result.response.clone())
    };
    host.service.runner.hub.publish_event(NewEvent::new(
        "chat.response",
        "rootAgent",
        Some(&row.user_id),
        Some(&row.session_id),
        json!({"response": event, "monitorWake": true}),
    ));
    host.service
        .publish_session_stats(&row.user_id, &row.session_id)
        .await;
    if !no_model && result.outcome != Some(TurnOutcome::Success) {
        // Stopped by a usage limit: the conversation waits again and says so.
        if crate::limit_wait::pending(db, &row.session_id)
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
        return Err(if text.is_empty() {
            "The continuation did not complete successfully".into()
        } else {
            text
        });
    }
    if delivery::EXTERNAL.contains(&destination.channel_type.as_str()) && !text.is_empty() {
        let destination = target(db, row, "delivering").await?;
        if destination.group_channel {
            return Err("The conversation now belongs to a group channel".into());
        }
        let response = Outbound {
            content: inbound::for_channel(&text),
            thread_id: destination.thread_id,
            ..Outbound::default()
        };
        delivery::deliver(
            db,
            &row.user_id,
            &destination.channel_type,
            &destination.channel_id,
            &response,
        )
        .await
        .map_err(|(_, error)| error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_unattended_model_turns_into_a_notice() {
        let failed = Some(TurnOutcome::Failed);
        let reply = |why: &str| format!("I encountered an error processing your message: {why}");
        assert!(no_model(failed, &reply(agent_host::NO_DEFAULT_MODEL)));
        assert!(!no_model(failed, &reply("provider timed out")));
        assert!(!no_model(
            Some(TurnOutcome::Success),
            agent_host::NO_DEFAULT_MODEL
        ));
    }
}
