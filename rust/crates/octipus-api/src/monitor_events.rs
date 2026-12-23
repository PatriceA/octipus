//! Match persisted API signals and gateway events against armed monitors.

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, Utc};
use octipus_agent::hub::{GatewayEvent, Hub};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;

use crate::{AppState, monitor_sample, pipeline::workspace::is_uuid};

/// `canonical`: JSON with sorted keys.
pub(crate) fn canonical(v: &Value) -> String {
    match v {
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&m[k])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => octipus_models::js::stringify(other),
    }
}

/// `field(value, path)`.
pub(crate) fn field<'a>(value: Option<&'a Value>, path: &str) -> Option<&'a Value> {
    let mut v = value?;
    for key in path.split('.').filter(|_| !path.is_empty()) {
        v = match v {
            Value::Object(object) => object.get(key)?,
            Value::Array(array) => {
                let index: usize = key.parse().ok()?;
                if key != index.to_string() {
                    return None;
                }
                array.get(index)?
            }
            _ => return None,
        };
    }
    Some(v)
}

/// `matches(condition, value, previous)`.
pub(crate) fn condition_matches(
    condition: &Value,
    value: Option<&Value>,
    previous: Option<&Value>,
) -> bool {
    let Some(value) = value else { return false };
    let wanted = condition.get("value");
    match condition.get("operator").and_then(Value::as_str) {
        Some("equals") => wanted.is_some_and(|w| canonical(value) == canonical(w)),
        Some("in") => wanted.and_then(Value::as_array).is_some_and(|a| {
            let actual = canonical(value);
            a.iter().any(|w| canonical(w) == actual)
        }),
        Some("contains") => {
            matches!((value, wanted), (Value::String(v), Some(Value::String(w))) if v.contains(w.as_str()))
        }
        Some("changed") => previous.is_some_and(|prev| canonical(value) != canonical(prev)),
        _ => false,
    }
}

/// Persist an event matching the session named by the API, or a gateway
/// event in the owner's workspace. A matched fallback check loses its lease.
pub(crate) async fn record(
    db: &PgPool,
    user_id: &str,
    kind: &str,
    session_id: Option<&str>,
    exact_session: bool,
    value: &Value,
    observed_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let candidates: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT m.id::text, coalesce(m.source->'condition', 'null'::jsonb)::text, CASE WHEN jsonb_typeof(m.source->'fallback') = 'object'
              THEN (m.previous->'event')::text ELSE m.previous::text END
         FROM monitors m JOIN sessions s ON s.id = m.session_id
         JOIN users u ON u.id = m.user_id
         LEFT JOIN workspaces w ON w.id = s.workspace_id
         LEFT JOIN workspaces own_default ON own_default.user_id = m.user_id
           AND own_default.kind = 'personal' AND own_default.is_default AND own_default.archived_at IS NULL
         WHERE m.user_id = $1::uuid AND s.user_id = m.user_id AND s.kind = 'chat'
           AND u.is_active AND s.status = 'active' AND m.status = 'armed' AND m.deadline > $5::timestamptz
           AND (s.workspace_id IS NULL OR (w.kind = 'personal' AND w.user_id = m.user_id AND w.archived_at IS NULL))
           AND date_trunc('milliseconds', m.created_at) <= $5::timestamptz
           AND coalesce(m.generation, '') = coalesce(s.context->>'conversationGeneration', s.context->>'clearedAt', '')
           AND m.source->>'kind' = 'event' AND m.source->>'type' = $2
           AND CASE WHEN $4 THEN m.session_id = $3::uuid
                    WHEN $3::uuid IS NULL THEN (s.workspace_id IS NULL OR w.is_default)
                    ELSE EXISTS (SELECT 1 FROM sessions emitted WHERE emitted.id = $3::uuid
                                 AND emitted.user_id = m.user_id
                                 AND coalesce(emitted.workspace_id, own_default.id)
                                     IS NOT DISTINCT FROM coalesce(s.workspace_id, own_default.id)) END
         ORDER BY m.id FOR UPDATE OF m",
    )
    .bind(user_id)
    .bind(kind)
    .bind(session_id)
    .bind(exact_session)
    .bind(observed_at.to_rfc3339())
    .fetch_all(&mut *tx)
    .await?;
    for (id, condition, previous) in candidates {
        let condition: Value =
            serde_json::from_str(&condition).map_err(|error| sqlx::Error::Decode(error.into()))?;
        let previous: Option<Value> = previous
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| sqlx::Error::Decode(error.into()))?;
        let path = condition["path"].as_str().unwrap_or_default();
        let Some(selected) = field(Some(value), path) else {
            continue;
        };
        let prior = previous.as_ref();
        let outcome =
            monitor_sample::evaluate(&condition, selected, prior.and_then(|v| v.get("value")));
        // A nonmatch only needs a write to establish a changed baseline
        // or clear an error. Rewriting it invalidates a concurrent fallback.
        if matches!(outcome, Ok((_, false)))
            && prior.is_none_or(|v| v.get("failure").is_none())
            && (condition["operator"] != "changed"
                || prior.is_some_and(|v| v.get("value").is_some()))
        {
            continue;
        }
        let reading = monitor_sample::record(prior, outcome, observed_at);
        sqlx::query(
            "UPDATE monitors SET status = CASE WHEN $2::jsonb IS NULL THEN status ELSE 'ready' END,
               observation = coalesce($2::jsonb, observation), previous = CASE
                 WHEN jsonb_typeof(source->'fallback') = 'object'
                 THEN jsonb_build_object('event', $4::jsonb, 'fallback', previous->'fallback')
                 ELSE $4::jsonb END,
               last_error = $5, last_checked_at = $3::timestamptz,
               lease_token = CASE WHEN $2::jsonb IS NULL THEN lease_token END,
               lease_until = CASE WHEN $2::jsonb IS NULL THEN lease_until END,
               updated_at = now() WHERE id = $1::uuid",
        )
        .bind(id)
        .bind(reading.observation.map(|v| v.to_string()))
        .bind(observed_at.to_rfc3339())
        .bind(reading.previous.to_string())
        .bind(reading.error)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

struct Subscription {
    hub: Arc<Hub>,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.bus().unsubscribe(self.id);
    }
}

async fn persist_batch(db: &PgPool, batch: Vec<GatewayEvent>) -> Result<(), sqlx::Error> {
    let owners: Vec<&str> = batch
        .iter()
        .filter_map(|e| e.event.user_id.as_deref())
        .collect();
    let kinds: Vec<&str> = batch.iter().map(GatewayEvent::kind).collect();
    let interested: HashSet<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT user_id::text, source->>'type' FROM monitors
         WHERE status = 'armed' AND source->>'kind' = 'event'
           AND user_id::text = ANY($1) AND source->>'type' = ANY($2)",
    )
    .bind(owners)
    .bind(kinds)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    for event in batch {
        let Some(user) = event.event.user_id else {
            continue;
        };
        let Some(at) = DateTime::from_timestamp_millis(event.timestamp) else {
            continue;
        };
        let kind = event.event.kind;
        if !interested.contains(&(user.clone(), kind.clone())) {
            continue;
        }
        let session_id = event.event.session_id.as_deref();
        let value = json!({
            "payload": event.event.payload, "sessionId": session_id, "source": event.event.source,
        });
        if let Err(error) = record(db, &user, &kind, session_id, false, &value, at).await {
            tracing::warn!(%error, "Could not persist a session monitor event");
        }
    }
    Ok(())
}

async fn watches_deltas(db: &PgPool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM monitors WHERE status = 'armed'
          AND source->>'kind' = 'event' AND source->>'type' = 'chat.delta')",
    )
    .fetch_one(db)
    .await
}

pub(crate) async fn run(state: Arc<AppState>) {
    let (Ok(db), Some(gateway)) = (state.db(), state.gateway()) else {
        return;
    };
    let hub = Arc::clone(gateway.hub());
    let (send, mut receive) = mpsc::channel::<GatewayEvent>(256);
    let watch_deltas = Arc::new(AtomicBool::new(
        watches_deltas(db).await.unwrap_or_default(),
    ));
    let dropped = Arc::new(AtomicUsize::new(0));
    let watch = Arc::clone(&watch_deltas);
    let lost = Arc::clone(&dropped);
    let id = hub.bus().subscribe(
        "*",
        Arc::new(move |event| {
            if !event.event.user_id.as_deref().is_some_and(is_uuid)
                || !event.event.session_id.as_deref().is_none_or(is_uuid)
            {
                return;
            }
            // Streaming deltas can crowd out one-shot events. Other types remain
            // eligible immediately when a new monitor is registered.
            if event.kind() == "chat.delta" && !watch.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(slot) = send.try_reserve() {
                slot.send(event.clone());
            } else {
                lost.fetch_add(1, Ordering::Relaxed);
            }
        }),
    );
    let _subscription = Subscription { hub, id };
    let mut refresh = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = refresh.tick() => {
                let count = dropped.swap(0, Ordering::Relaxed);
                if count > 0 {
                    tracing::warn!(count, "Session monitor event queue was full");
                }
                match watches_deltas(db).await {
                    Ok(enabled) => watch_deltas.store(enabled, Ordering::Relaxed),
                    Err(error) => tracing::warn!(%error, "Could not refresh session monitor event types"),
                }
            }
            Some(first) = receive.recv() => {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let mut batch = vec![first];
                while batch.len() < 256 {
                    let Ok(event) = receive.try_recv() else { break };
                    batch.push(event);
                }
                if let Err(error) = persist_batch(db, batch).await {
                    tracing::warn!(%error, "Could not read the active session monitor event types");
                }
            }
        }
    }
}
