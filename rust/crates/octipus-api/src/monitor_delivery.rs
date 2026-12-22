//! Resume a monitor in its own conversation, under the session turn queue.

use std::{sync::Arc, time::Duration};

use octipus_agent::{hub::NewEvent, neutralize_delimiters, root_turn::TurnOutcome, wrap_untrusted};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    AppState, monitor_events, monitor_probe, monitors,
    routes::channels::{delivery, inbound, registry::Outbound},
};

const MAX_OBSERVED: usize = 16_000;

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
        "matched": row.observation,
        "current": current,
    });
    let observed = wrap_untrusted("monitor observation", &observation.to_string());
    let continuation = neutralize_delimiters(&row.continuation);
    format!(
        "Monitor wake-up ({}).\nSaved continuation: {continuation}\n\nCheck the current state before further action. \
         Continue only within the original task authorization.\n\n{observed}",
        row.id,
    )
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
        Some(value) if value.to_string().encode_utf16().count() <= MAX_OBSERVED => {
            json!({"at": now, "value": value})
        }
        _ => {
            json!({"at": now, "unavailable": true, "reason": "The selected current value was missing or too large"})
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
    host.service.runner.hub.publish_event(NewEvent::new(
        "chat.response",
        "rootAgent",
        Some(&row.user_id),
        Some(&row.session_id),
        json!({"response": result.to_json()}),
    ));
    host.service
        .publish_session_stats(&row.user_id, &row.session_id)
        .await;
    if result.outcome != Some(TurnOutcome::Success) {
        return Err(if result.response.is_empty() {
            "The continuation did not complete successfully".into()
        } else {
            result.response
        });
    }
    if delivery::EXTERNAL.contains(&destination.channel_type.as_str())
        && !result.response.is_empty()
    {
        let destination = target(db, row, "delivering").await?;
        if destination.group_channel {
            return Err("The conversation now belongs to a group channel".into());
        }
        let response = Outbound {
            content: inbound::for_channel(&result.response),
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
