//! Native monitor checks and wake-up scheduling. A check may be retried after
//! its lease expires. A continuation that started is never replayed blindly.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use tokio::task::JoinSet;

use crate::{AppState, monitor_delivery, monitor_events, monitor_probe, monitor_sample};

const CHECKS: usize = 5;
const DELIVERIES: usize = 10;
const TICK: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(35);
const RENEW_INTERVAL: Duration = Duration::from_secs(20);

// Monitors are attached to a personal session and its original conversation
// generation. SQL coalesces the same legacy keys as `generation_of`.
const LIVE_SCOPE: &str = "EXISTS (
    SELECT 1 FROM sessions s JOIN users u ON u.id = s.user_id
    WHERE s.id = m.session_id AND s.user_id = m.user_id AND u.is_active
      AND s.kind = 'chat' AND s.status = 'active'
      AND coalesce(s.context->>'conversationGeneration', s.context->>'clearedAt', '') = coalesce(m.generation, '')
      AND (s.workspace_id IS NULL OR EXISTS (
          SELECT 1 FROM workspaces w WHERE w.id = s.workspace_id AND w.kind = 'personal'
             AND w.user_id = m.user_id AND w.archived_at IS NULL
      ))
)";

const CANCELLED: &str = "Session was cleared, archived, or is no longer active";
const INTERRUPTED: &str =
    "Continuation was interrupted. Review the session before creating another monitor.";
const SCOPE_LOST: &str = "The conversation changed after the continuation started. Review the session before creating another monitor.";

#[derive(Debug, Deserialize)]
pub(crate) struct Monitor {
    pub(crate) id: String,
    pub(crate) user_id: String,
    pub(crate) session_id: String,
    #[serde(deserialize_with = "generation")]
    pub(crate) generation: String,
    pub(crate) role: String,
    pub(crate) name: String,
    pub(crate) continuation: String,
    pub(crate) source: Value,
    pub(crate) interval_seconds: i32,
    pub(crate) deadline: String,
    pub(crate) previous: Option<Value>,
    pub(crate) observation: Option<Value>,
    pub(crate) last_error: Option<String>,
    pub(crate) lease_token: String,
    updated_at: String,
}

fn generation<'de, D: Deserializer<'de>>(value: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(value)?.unwrap_or_default())
}

async fn sweep(db: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "WITH candidates AS (
            SELECT m.id FROM monitors m
            WHERE (m.status = 'delivering' AND (m.lease_until IS NULL OR m.lease_until <= now()))
               OR (m.status IN ('armed', 'paused', 'ready') AND NOT {LIVE_SCOPE})
            ORDER BY m.id LIMIT 100 FOR UPDATE OF m SKIP LOCKED
         )
         UPDATE monitors m SET
            status = CASE WHEN m.status = 'delivering' THEN 'blocked' ELSE 'cancelled' END,
            last_error = CASE WHEN m.status = 'delivering' THEN $1 ELSE $2 END,
            lease_token = NULL, lease_until = NULL, updated_at = now()
         FROM candidates WHERE m.id = candidates.id"
    )))
    .bind(INTERRUPTED)
    .bind(CANCELLED)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Job {
    Check,
    Deliver,
}

async fn claim(db: &PgPool, job: Job, slots: usize) -> Result<Vec<Monitor>, sqlx::Error> {
    let (due, order) = match job {
        Job::Check => (
            "m.status = 'armed' AND least(m.next_check_at, m.deadline) <= now()",
            "least(m.next_check_at, m.deadline), m.id",
        ),
        Job::Deliver => (
            "m.status = 'ready'
             AND NOT EXISTS (SELECT 1 FROM monitors pending WHERE pending.session_id = m.session_id AND (
                 pending.status = 'delivering' OR (pending.status = 'ready'
                   AND (pending.created_at, pending.id) < (m.created_at, m.id))))",
            "m.created_at, m.id",
        ),
    };
    let rows = sqlx::query_scalar::<_, String>(AssertSqlSafe(format!(
        "WITH candidates AS (
            SELECT m.id FROM monitors m
            WHERE ({due}) AND (m.lease_until IS NULL OR m.lease_until <= now()) AND {LIVE_SCOPE}
            ORDER BY {order} LIMIT $1 FOR UPDATE OF m SKIP LOCKED
         )
         UPDATE monitors m SET lease_token = gen_random_uuid(), lease_until = now() + interval '60 seconds'
         FROM candidates WHERE m.id = candidates.id
         RETURNING to_jsonb(m)::text"
    )))
    .bind(i64::try_from(slots).unwrap_or_default())
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| serde_json::from_str(row).map_err(|error| sqlx::Error::Decode(error.into())))
        .collect()
}

#[derive(Default)]
struct Check {
    next_at: Option<String>,
    observation: Option<Value>,
    previous: Option<Value>,
    checked_at: Option<String>,
    error: Option<String>,
}

fn iso(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) fn observation(reason: &str, now: DateTime<Utc>, value: &Value) -> Value {
    json!({"reason": reason, "observedAt": iso(now), "value": value})
}

fn parsed_time(value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|error| error.to_string())
}

async fn observe(state: &Arc<AppState>, monitor: &Monitor) -> Check {
    let now = Utc::now();
    let previous = monitor.previous.as_ref();
    let fallback = monitor.source["kind"] == "event" && monitor.source["fallback"].is_object();
    let baseline = if fallback {
        previous.and_then(|v| v.get("fallback"))
    } else {
        previous
    };
    let deadline = parsed_time(&monitor.deadline).unwrap_or(now);
    if deadline <= now {
        return Check {
            observation: Some(observation(
                "timeout",
                now,
                &json!({
                    "lastError": monitor.last_error,
                    "lastObservation": baseline.and_then(|v| v.get("value")).or_else(|| previous?.get("event")?.get("value"))
                        .map(|value| json!({"value": value})),
                }),
            )),
            checked_at: Some(iso(now)),
            error: monitor.last_error.clone(),
            ..Check::default()
        };
    }

    let source = &monitor.source;
    let outcome = match source["kind"].as_str() {
        Some("time") => match source["at"]
            .as_str()
            .ok_or_else(|| "Wake time is missing".to_owned())
            .and_then(parsed_time)
        {
            Ok(at) if at <= now => {
                return Check {
                    observation: Some(observation("matched", now, &source["at"])),
                    checked_at: Some(iso(now)),
                    ..Check::default()
                };
            }
            Ok(at) => {
                return Check {
                    next_at: Some(iso(at.min(deadline))),
                    checked_at: Some(iso(now)),
                    ..Check::default()
                };
            }
            Err(error) => Err(error),
        },
        Some("event") if source.get("fallback").is_none_or(Value::is_null) => {
            return Check {
                next_at: Some(iso(deadline)),
                ..Check::default()
            };
        }
        Some("tool" | "browser" | "event") => observe_probe(state, monitor, baseline).await,
        _ => Err("Unsupported monitor source".into()),
    };

    let next_at = Some(iso((now
        + chrono::TimeDelta::seconds(i64::from(monitor.interval_seconds)))
    .min(deadline)));
    let checked_at = Some(iso(now));
    let mut reading = monitor_sample::record(baseline, outcome, now);
    // An event and its fallback probe can select different fields. Never
    // compare a shortened fallback preview with an event's changed baseline.
    if fallback {
        reading.previous =
            json!({"fallback":reading.previous, "event": previous.and_then(|v| v.get("event"))});
    }
    Check {
        observation: reading.observation,
        previous: Some(reading.previous),
        next_at,
        checked_at,
        error: reading.error,
    }
}

async fn observe_probe(
    state: &Arc<AppState>,
    monitor: &Monitor,
    baseline: Option<&Value>,
) -> Result<(Value, bool), String> {
    let value = tokio::time::timeout(PROBE_TIMEOUT, monitor_probe::observe(state, monitor))
        .await
        .map_err(|_| "Monitor probe timed out".to_owned())??;
    if crate::cron::truthy(value.get("error")) || value.get("success") == Some(&Value::Bool(false))
    {
        return Err(value.get("error").map_or_else(
            || "Probe failed".to_owned(),
            |error| {
                error
                    .as_str()
                    .map_or_else(|| error.to_string(), str::to_owned)
            },
        ));
    }
    let source = &monitor.source;
    let condition = if source["kind"] == "event" {
        &source["fallback"]["condition"]
    } else {
        &source["condition"]
    };
    let path = condition["path"].as_str().unwrap_or_default();
    let selected = monitor_events::field(Some(&value), path).ok_or("Observed field is missing")?;
    let previous = baseline.and_then(|value| value.get("value"));
    monitor_sample::evaluate(condition, selected, previous)
}

pub(super) fn short_error(error: &str) -> String {
    error.chars().filter(|ch| *ch != '\0').take(1000).collect()
}

async fn check(state: &Arc<AppState>, db: &PgPool, monitor: &Monitor) -> Result<(), sqlx::Error> {
    let result = observe(state, monitor).await;
    let changed = sqlx::query(AssertSqlSafe(format!(
        "UPDATE monitors m SET
            status = CASE WHEN $3::jsonb IS NULL THEN status ELSE 'ready' END,
            observation = coalesce($3::jsonb, observation), previous = coalesce($4::jsonb, previous),
            next_check_at = CASE WHEN $3::jsonb IS NOT NULL THEN now() ELSE coalesce($5::timestamptz, next_check_at) END,
            last_error = CASE WHEN $6::timestamptz IS NULL THEN last_error ELSE $7 END,
            last_checked_at = coalesce($6::timestamptz, last_checked_at),
            lease_token = NULL, lease_until = NULL, updated_at = now()
         WHERE id = $1::uuid AND lease_token = $2::uuid AND lease_until > now() AND status = 'armed'
            AND updated_at = $8::timestamptz AND {LIVE_SCOPE}"
    )))
    .bind(&monitor.id)
    .bind(&monitor.lease_token)
    .bind(result.observation.map(|value| value.to_string()))
    .bind(result.previous.map(|value| value.to_string()))
    .bind(result.next_at)
    .bind(result.checked_at)
    .bind(result.error)
    .bind(&monitor.updated_at)
    .execute(db)
    .await?;
    if changed.rows_affected() == 0 {
        // An event may have updated the baseline while the probe was out.
        // Release only this check's lease without changing the new state.
        sqlx::query(
            "UPDATE monitors SET lease_token = NULL, lease_until = NULL
                     WHERE id = $1::uuid AND lease_token = $2::uuid AND status = 'armed'",
        )
        .bind(&monitor.id)
        .bind(&monitor.lease_token)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Start the continuation after acquiring the session's turn, or immediately
/// before steering its running root. A queued ready monitor is still cancellable.
pub(crate) async fn begin_delivery(state: &AppState, monitor: &Monitor) -> Result<bool, String> {
    let db = state.db().map_err(|error| error.to_string())?;
    let changed = sqlx::query(AssertSqlSafe(format!(
        "UPDATE monitors m SET status = 'delivering', updated_at = now()
         WHERE id = $1::uuid AND status = 'ready' AND lease_token = $2::uuid
            AND lease_until > now() AND {LIVE_SCOPE}"
    )))
    .bind(&monitor.id)
    .bind(&monitor.lease_token)
    .execute(db)
    .await
    .map_err(|error| error.to_string())?;
    Ok(changed.rows_affected() == 1)
}

async fn renew(db: &PgPool, monitor: &Monitor) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(AssertSqlSafe(format!(
        "UPDATE monitors m SET lease_until = now() + interval '60 seconds'
         WHERE id = $1::uuid AND lease_token = $2::uuid AND lease_until > now()
           AND status IN ('ready', 'delivering') AND {LIVE_SCOPE}"
    )))
    .bind(&monitor.id)
    .bind(&monitor.lease_token)
    .execute(db)
    .await?;
    Ok(result.rows_affected() == 1)
}

async fn finish(db: &PgPool, monitor: &Monitor, error: Option<String>) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE monitors m SET
            status = CASE WHEN NOT {LIVE_SCOPE} THEN CASE WHEN status = 'delivering' THEN 'blocked' ELSE 'cancelled' END
                        WHEN status = 'ready' THEN 'ready'
                        WHEN $3::text IS NULL THEN 'completed' ELSE 'blocked' END,
            last_error = CASE WHEN NOT {LIVE_SCOPE} THEN CASE WHEN status = 'delivering' THEN $5 ELSE $4 END
                        WHEN $3::text IS NULL AND observation->>'reason' = 'probe_error' THEN observation->'value'->>'error'
                        ELSE $3 END,
            updated_at = now(),
            lease_token = NULL, lease_until = NULL
         WHERE id = $1::uuid AND lease_token = $2::uuid AND lease_until > now()
            AND status IN ('ready', 'delivering')"
    )))
    .bind(&monitor.id)
    .bind(&monitor.lease_token)
    .bind(error.as_deref().map(short_error))
    .bind(CANCELLED)
    .bind(SCOPE_LOST)
    .execute(db)
    .await?;
    Ok(())
}

async fn deliver(state: &Arc<AppState>, db: &PgPool, monitor: &Monitor) -> Result<(), sqlx::Error> {
    let result = {
        let run = monitor_delivery::deliver(state, monitor);
        tokio::pin!(run);
        let mut heartbeat =
            tokio::time::interval_at(tokio::time::Instant::now() + RENEW_INTERVAL, RENEW_INTERVAL);
        loop {
            tokio::select! {
                result = &mut run => break result,
                _ = heartbeat.tick() => {
                    if !renew(db, monitor).await? {
                        break Err("Continuation no longer has a valid monitor lease".into());
                    }
                }
            }
        }
    };
    finish(db, monitor, result.err()).await
}

async fn schedule(
    state: &Arc<AppState>,
    db: &PgPool,
    workers: &mut JoinSet<()>,
    job: Job,
    max: usize,
) {
    let slots = max.saturating_sub(workers.len());
    if slots == 0 {
        return;
    }
    match claim(db, job, slots).await {
        Ok(monitors) => {
            for monitor in monitors {
                let state = Arc::clone(state);
                let db = db.clone();
                workers.spawn(async move {
                    let result = match job {
                        Job::Check => check(&state, &db, &monitor).await,
                        Job::Deliver => deliver(&state, &db, &monitor).await,
                    };
                    if let Err(error) = result {
                        tracing::error!(%error, monitor_id = %monitor.id, "Monitor processing failed");
                    }
                });
            }
        }
        Err(error) => tracing::error!(%error, "Could not claim monitors"),
    }
}

pub(crate) async fn run_loop(state: Arc<AppState>) {
    let Ok(db) = state.db() else {
        return;
    };
    let mut timer = tokio::time::interval(TICK);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut checks = JoinSet::new();
    let mut deliveries = JoinSet::new();
    loop {
        tokio::select! {
            _ = timer.tick() => {
                if let Err(error) = sweep(db).await {
                    tracing::error!(%error, "Could not recover monitors");
                }
                schedule(&state, db, &mut deliveries, Job::Deliver, DELIVERIES).await;
                schedule(&state, db, &mut checks, Job::Check, CHECKS).await;
            }
            Some(result) = checks.join_next(), if !checks.is_empty() => {
                if let Err(error) = result { tracing::error!(%error, "Monitor check task stopped"); }
            }
            Some(result) = deliveries.join_next(), if !deliveries.is_empty() => {
                if let Err(error) = result { tracing::error!(%error, "Monitor delivery task stopped"); }
            }
        }
    }
}
