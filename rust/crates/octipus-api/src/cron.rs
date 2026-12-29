//! The schedule-hook claim of the cron tick (`processCronTick` and
//! `claimDueHook`, src/core/cron-runner.ts).
//!
//! Every instance reads the due `schedule` hooks and claims each with a
//! compare-and-set on `next_run_at` (millisecond precision, as Node compares
//! the value it read into a JS `Date`): the claim moves `next_run_at` on, or
//! clears it and disables a one-shot, before anything runs. Only the instance
//! whose `UPDATE` matches gets the hook, so two consumers never run the same
//! due slot twice.
//!
//! [`CronOwner`] (`OCTIPUS_CRON_OWNER`, default `rust`) decides whether
//! `octipus serve` runs [`run_loop`]; `off` leaves the topic to another
//! process on the same database.
//! Claimed hooks are fired by [`crate::schedule_fire`]; each tick also runs
//! the follow-up sweep ([`crate::reminders`]) and, once a day, the memory
//! repair ([`octipus_memory::repair`]) and the vector index ensure
//! ([`octipus_db::vector_indexes`]).

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use octipus_core::config::Env;
use serde_json::Value;
use sqlx::PgPool;

use crate::routes::recurring_tasks::next_cron;
use crate::schedule_fire::{self, Outcome, is_native};

/// A due `schedule` hook as the tick read it.
#[derive(Debug, Clone, PartialEq)]
pub struct DueHook {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub action: String,
    pub trigger_config: Value,
    pub action_config: Value,
    pub conditions: Value,
    pub cooldown_ms: Option<i32>,
    pub max_executions: Option<i32>,
    pub execution_count: i32,
    pub last_executed_at_ms: Option<i64>,
    /// `next_run_at` as epoch milliseconds (what Node's `Date` holds).
    pub next_run_at_ms: i64,
}

/// A hook this instance claimed: its run is now this instance's to fire.
#[derive(Debug, Clone, PartialEq)]
pub struct Claimed {
    pub hook: DueHook,
    /// The `next_run_at` the claim wrote (`None` for a one-shot).
    pub next_run_at: Option<String>,
}

/// JavaScript truthiness of a JSON value (`!!v`).
pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `isDatetimeTask`: a `scheduledAt` and no `cronExpression`.
#[must_use]
pub fn is_one_shot(trigger_config: &Value) -> bool {
    truthy(trigger_config.get("scheduledAt")) && !truthy(trigger_config.get("cronExpression"))
}

/// Neither the workspace of a row of `hooks` nor that of its chat is being
/// deleted.
pub(crate) const NOT_DELETING: &str = "NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.kind = 'deleting' AND
    (w.id = hooks.workspace_id OR w.id = (SELECT s.workspace_id FROM sessions s WHERE s.id = hooks.session_id)))";

/// The enabled `schedule` hooks whose `next_run_at` is at or before `now`.
///
/// # Errors
/// The database error, or a stored `trigger_config` that is not JSON.
pub async fn due_hooks(db: &PgPool, now: DateTime<Utc>) -> Result<Vec<DueHook>, sqlx::Error> {
    let rows: Vec<DueRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id::text, user_id::text, name, action::text, trigger_config::text,
                action_config::text, coalesce(conditions, '[]')::text, cooldown_ms,
                max_executions, execution_count,
                floor(extract(epoch FROM last_executed_at) * 1000)::bigint,
                floor(extract(epoch FROM next_run_at) * 1000)::bigint
           FROM hooks
          WHERE trigger = 'schedule' AND is_enabled AND next_run_at IS NOT NULL
            AND next_run_at <= timestamptz 'epoch' + $1::bigint * interval '1 millisecond'
            AND {NOT_DELETING}"
    )))
    .bind(now.timestamp_millis())
    .fetch_all(db)
    .await?;
    let json =
        |s: &str| serde_json::from_str::<Value>(s).map_err(|e| sqlx::Error::Decode(e.into()));
    rows.into_iter()
        .map(|r| {
            Ok(DueHook {
                trigger_config: json(&r.4)?,
                action_config: json(&r.5)?,
                conditions: json(&r.6)?,
                id: r.0,
                user_id: r.1,
                name: r.2,
                action: r.3,
                cooldown_ms: r.7,
                max_executions: r.8,
                execution_count: r.9,
                last_executed_at_ms: r.10,
                next_run_at_ms: r.11,
            })
        })
        .collect()
}

type DueRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<i32>,
    Option<i32>,
    i32,
    Option<i64>,
    i64,
);

/// `claimDueHook`: move `next_run_at` to `next` (ISO text; `None` clears it)
/// and disable a one-shot, only if the row still holds the `next_run_at` the
/// tick read and is enabled; `updated_at` is `now` in whole milliseconds,
/// like a JS `Date`. `true` when this call won the hook.
///
/// # Errors
/// The database error.
pub async fn claim_due_hook(
    db: &PgPool,
    hook: &DueHook,
    next: Option<&str>,
    one_shot: bool,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let claimed: Option<i32> = sqlx::query_scalar(
        "UPDATE hooks SET next_run_at = $2::timestamptz,
                is_enabled = CASE WHEN $3 THEN false ELSE is_enabled END,
                updated_at = timestamptz 'epoch' + $4::bigint * interval '1 millisecond'
          WHERE id = $1::uuid AND is_enabled
            AND date_trunc('milliseconds', next_run_at) = timestamptz 'epoch' + $5::bigint * interval '1 millisecond'
         RETURNING 1",
    )
    .bind(&hook.id)
    .bind(next)
    .bind(one_shot)
    .bind(now.timestamp_millis())
    .bind(hook.next_run_at_ms)
    .fetch_optional(db)
    .await?;
    Ok(claimed.is_some())
}

/// The claim half of one cron tick: every due hook this instance won, in the
/// order read. Firing them is the caller's (Node: `fireClaimedScheduleHook`,
/// not awaited).
///
/// A recurring hook whose `cronExpression` is missing, not a string or gives
/// an invalid date is left due and logged; Node throws there ("Invalid time
/// value") and abandons the rest of its tick (plan deviation, item 3d).
///
/// # Errors
/// The database error of the due-hook read. A failed claim is logged and the
/// tick goes on with the next hook.
pub async fn claim_due(db: &PgPool, now: DateTime<Utc>) -> Result<Vec<Claimed>, sqlx::Error> {
    let mut claimed = Vec::new();
    for hook in due_hooks(db, now).await? {
        let one_shot = is_one_shot(&hook.trigger_config);
        let next = if one_shot {
            None
        } else {
            let cron = hook
                .trigger_config
                .get("cronExpression")
                .and_then(Value::as_str);
            let Some(next) = cron.and_then(next_cron) else {
                tracing::error!(hook_id = %hook.id, "Scheduled hook has no valid cron expression; left due");
                continue;
            };
            Some(next)
        };
        match claim_due_hook(db, &hook, next.as_deref(), one_shot, now).await {
            Ok(true) => claimed.push(Claimed {
                hook,
                next_run_at: next,
            }),
            Ok(false) => {
                tracing::debug!(hook_id = %hook.id, "Scheduled hook claimed elsewhere since this tick read it; skipping");
            }
            Err(err) => tracing::error!(hook_id = %hook.id, %err, "Scheduled hook claim failed"),
        }
    }
    Ok(claimed)
}

/// Who consumes the cron topic (`OCTIPUS_CRON_OWNER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CronOwner {
    /// Unset: this process when it has a database, else none.
    Default,
    /// `rust`: this process; a database is required.
    Rust,
    /// `off`: another process on the same database.
    Off,
}

impl CronOwner {
    /// `OCTIPUS_CRON_OWNER`: unset, `rust` or `off`.
    ///
    /// # Errors
    /// Any other value (the retired `node` too), so a typo or a pre-cutover
    /// setting never leaves the topic without an owner.
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.map(str::trim) {
            None | Some("") => Ok(Self::Default),
            Some("rust") => Ok(Self::Rust),
            Some("off") => Ok(Self::Off),
            Some(other) => Err(format!(
                "OCTIPUS_CRON_OWNER must be rust or off, not {other:?}"
            )),
        }
    }
}

pub use crate::routes::backups::set_application_dsn;

#[path = "heartbeat.rs"]
pub mod heartbeat;

#[path = "cron_sweeps.rs"]
pub mod sweeps;

/// The parts of `processCronTick` that read the install's live settings, so
/// they need the front's state rather than [`run_loop`]'s pool: once per
/// tick from the process that owns the cron topic. First the hourly session
/// cleanup ([`cleanup_sessions`], awaited like Node), then the retention
/// sweeps ([`sweeps::tick`]: knowledge, agent history, trajectories, logs and
/// media cache, in Node's order and intervals). The daily backup
/// (`maybeRunScheduledBackup`, src/core/cron-runner.ts:689), not awaited,
/// as Node; it guards against a second run itself. Then the heartbeats
/// (`maybeRunHeartbeats`, [`heartbeat`]): their turns are handed off, the
/// gate is awaited.
pub async fn state_tick(state: &Arc<crate::AppState>) {
    maybe_cleanup_sessions(state, Utc::now()).await;
    // Merged pull requests settle their sessions.
    crate::session_settle::spawn_sweep(state, Utc::now());
    sweeps::tick(state, Utc::now()).await;
    // Plugin schedules and marketplace ticks, then the listen ticks: spawned,
    // not awaited, as Node fires them from `processCronTick`.
    let now = Utc::now();
    drop(crate::plugin_ticks::run_due_plugin_schedules(state, now).await);
    let market = Arc::clone(state);
    tokio::spawn(async move {
        crate::plugin_ticks::maybe_run_update_check(&market, now).await;
        crate::plugin_ticks::maybe_run_revocation_tick(&market, now).await;
    });
    let deletions = Arc::clone(state);
    tokio::spawn(async move { crate::routes::workspace_deletion::sweep(&deletions).await });
    let changes = Arc::clone(state);
    tokio::spawn(async move { crate::connection_changes::runner::tick(&changes).await });
    let listen = Arc::clone(state);
    tokio::spawn(async move {
        crate::listen_tick::run_channel_listen_tick(&listen, now).await;
        crate::listen_tick::run_room_listen_tick(&listen, now).await;
    });
    match crate::routes::backups::maybe_run_scheduled(state, Utc::now()).await {
        Ok(true) => tracing::info!("Scheduled backup started"),
        Ok(false) => {}
        Err(err) => tracing::error!(%err, "Scheduled backup check failed"),
    }
    if let Err(err) = heartbeat::maybe_run(state, Utc::now(), &heartbeat::Live::new(state)).await {
        tracing::error!(%err, "Heartbeat tick failed");
    }
}

/// `SESSION_CLEANUP_INTERVAL_MS`: hourly.
const SESSION_CLEANUP_EVERY_MS: i64 = 3_600_000;
/// `lastSessionCleanup` (epoch ms): 0, so the first tick after boot sweeps.
static LAST_SESSION_CLEANUP: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
/// `deleteExpired`'s default batch; the next hourly sweep takes the rest.
const SESSION_DELETE_BATCH: i64 = 500;
/// `notActivelySupervised` (src/db/repositories/session-repository.ts):
/// no open companion goal owns the session.
pub(crate) const NOT_SUPERVISED: &str = "NOT EXISTS (SELECT 1 FROM companion_session_links l JOIN companion_goals g ON g.id = l.goal_id \
     WHERE l.session_id = s.id AND l.active AND l.ownership = 'owner' AND g.state NOT IN ('completed', 'cancelled') \
     AND g.user_id = s.user_id AND g.workspace_id = s.workspace_id)";

/// `maybeCleanupSessions`: [`cleanup_sessions`] when an hour has passed
/// since the last one; its failure is logged.
async fn maybe_cleanup_sessions(state: &crate::AppState, now: DateTime<Utc>) {
    if !sweeps::due(
        &LAST_SESSION_CLEANUP,
        now.timestamp_millis(),
        SESSION_CLEANUP_EVERY_MS,
    ) {
        return;
    }
    if let Err(err) = cleanup_sessions(state, now).await {
        tracing::error!(%err, "Session cleanup failed");
    }
}

/// The session cleanup of the cron tick (`maybeCleanupSessions`,
/// src/core/cron-runner.ts:138): archive active, unpinned, unsupervised
/// webchat sessions idle for 7 days (`cleanupOldWebchatSessions`), then,
/// when `sessions.retentionDays` is above 0, delete sessions idle past it
/// (`deleteExpired`): never a pinned or supervised one, one with a running
/// agent, a pending monitor or open channel work. A snoozed session is idle
/// only from the end of its snooze. Each candidate is locked,
/// checked again and deleted in one transaction that also holds settings
/// writes off until commit. An unreadable or invalid
/// retention policy deletes nothing. Returns `(archived, deleted)`.
///
/// # Errors
/// The database error; a native-less state sweeps nothing.
pub async fn cleanup_sessions(
    state: &crate::AppState,
    now: DateTime<Utc>,
) -> Result<(usize, usize), sqlx::Error> {
    let Ok(db) = state.db() else {
        return Ok((0, 0));
    };
    let archived: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE sessions s SET status = 'completed', completed_at = $1::timestamptz, updated_at = $1::timestamptz \
          WHERE s.status = 'active' AND s.channel_type = 'webchat' AND s.pinned = false \
            AND {NOT_SUPERVISED} AND greatest(s.updated_at, s.snoozed_until) < $1::timestamptz - interval '7 days' RETURNING s.id::text"
    )))
    .bind(now.to_rfc3339())
    .fetch_all(db)
    .await?;
    if !archived.is_empty() {
        tracing::info!(
            archived = archived.len(),
            "Session cleanup: archived old webchat sessions"
        );
        crate::routes::sessions::sessions_removed(state, &archived);
        // Idle for a week is settled too.
        crate::session_settle::actions::spawn(db, archived.clone());
    }

    // The policy is read from the database, not the settings snapshot: a
    // warm snapshot outlives a settings outage, and deletion must not.
    let Some(env) = state.native.as_ref().map(|n| n.settings().env()) else {
        return Ok((archived.len(), 0));
    };
    let Some(retention_days) = stored_retention_days(db, env).await else {
        // Fail closed: an unreadable or invalid policy deletes nothing.
        tracing::warn!(
            "Session cleanup: sessions.retentionDays unavailable or invalid; no session deleted"
        );
        return Ok((archived.len(), 0));
    };
    let mut deleted = 0;
    if retention_days > 0 {
        let cutoff = now - chrono::Duration::days(retention_days);
        let expired = format!(
            "s.pinned = false AND {NOT_SUPERVISED} AND greatest(s.updated_at, s.snoozed_until) < $1::timestamptz \
             AND NOT EXISTS (SELECT 1 FROM agents a WHERE a.session_id = s.id AND a.status = 'running') \
             AND NOT EXISTS (SELECT 1 FROM monitors m WHERE m.session_id = s.id AND m.status IN ('armed', 'paused', 'ready', 'delivering')) \
             AND NOT EXISTS (SELECT 1 FROM tasks t WHERE t.source = 'channel' AND t.status IN ('open', 'in_progress') AND t.source_ref->>'sessionId' = s.id::text)"
        );
        let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT s.id::text FROM sessions s WHERE {expired} ORDER BY s.updated_at LIMIT $2"
        )))
        .bind(cutoff.to_rfc3339())
        .bind(SESSION_DELETE_BATCH)
        .fetch_all(db)
        .await?;
        // The recheck locks the row and deletes in the same transaction: a
        // pin or resume committed meanwhile is seen (Postgres rechecks the
        // locked row's new version), one started later waits for the delete.
        // ponytail: agents/monitors/tasks have no FK to sessions, so a row
        // inserted there after the recheck is not blocked (Node's window too).
        let recheck = format!(
            "SELECT s.id::text FROM sessions s WHERE {expired} AND s.id = $2::uuid FOR UPDATE OF s"
        );
        for id in ids {
            let mut tx = db.begin().await?;
            let still: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(recheck.clone()))
                .bind(cutoff.to_rfc3339())
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?;
            if still.is_none() {
                continue;
            }
            // The policy must still be readable and unchanged at delete time,
            // and stay so until commit: SHARE blocks every settings INSERT,
            // UPDATE and DELETE (first insertion of the policy row included)
            // until this delete commits, and waits for writers in flight.
            // ponytail: table lock, held one session delete long; a per-key
            // advisory lock taken by every settings writer if that ever bites.
            sqlx::query("LOCK TABLE settings IN SHARE MODE")
                .execute(&mut *tx)
                .await?;
            if stored_retention_days(&mut *tx, env).await != Some(retention_days) {
                tracing::warn!(
                    "Session cleanup: sessions.retentionDays changed or unreadable; sweep stopped"
                );
                break;
            }
            if !crate::routes::sessions::delete_in(&mut tx, &id).await? {
                continue;
            }
            tx.commit().await?;
            crate::routes::sessions::sessions_removed(state, std::slice::from_ref(&id));
            crate::trace_store::session_deleted(state, &id).await;
            deleted += 1;
        }
        if deleted > 0 {
            tracing::info!(
                deleted,
                retention_days,
                "Session cleanup: deleted sessions past retention"
            );
        }
    }
    Ok((archived.len(), deleted))
}

/// `sessions.retentionDays` as stored now (row, else registry variable or
/// default), validated by [`retention_days`]; `None` when the settings table
/// cannot be read.
async fn stored_retention_days<'e>(db: impl sqlx::PgExecutor<'e>, env: &Env) -> Option<i64> {
    const KEY: &str = "sessions.retentionDays";
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT key, value, value_type FROM settings WHERE key = $1")
            .bind(KEY)
            .fetch_all(db)
            .await
            .map_err(|err| tracing::warn!(%err, "Session cleanup: settings unreadable"))
            .ok()?;
    let settings = crate::pipeline::settings::Settings::resolve(&rows, env);
    retention_days(settings.service.get(KEY))
}

/// `sessions.retentionDays` as Node's config schema accepts it
/// (`z.number().int().min(0).max(3650)`); `None` for an unreadable
/// settings snapshot or any other value.
fn retention_days(v: Option<&Value>) -> Option<i64> {
    v?.as_i64().filter(|d| (0..=3650).contains(d))
}

/// The enabled `schedule` hooks whose action Rust cannot run yet
/// ([`is_native`]), as `(id, action)`.
///
/// # Errors
/// The database error, or a stored `action_config` that is not JSON.
pub async fn non_native_hooks(db: &PgPool) -> Result<Vec<(String, String)>, sqlx::Error> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id::text, action::text, action_config::text FROM hooks
          WHERE trigger = 'schedule' AND is_enabled ORDER BY id",
    )
    .fetch_all(db)
    .await?;
    let mut out = Vec::new();
    for (id, action, config) in rows {
        let config: Value =
            serde_json::from_str(&config).map_err(|e| sqlx::Error::Decode(e.into()))?;
        if !is_native(&action, &config) {
            out.push((id, action));
        }
    }
    Ok(out)
}

/// One tick of the schedule hooks: claim what is due at `now`, then fire
/// each claimed hook on its own task (Node does not await them either, so a
/// slow run never holds up the others). The handles are for tests.
///
/// # Errors
/// The database error of the due-hook read.
pub async fn tick(
    db: &PgPool,
    env: &Arc<Env>,
    now: DateTime<Utc>,
) -> Result<Vec<tokio::task::JoinHandle<Outcome>>, sqlx::Error> {
    let claimed = claim_due(db, now).await?;
    if !claimed.is_empty() {
        tracing::info!(count = claimed.len(), "Processing due scheduled hooks");
    }
    Ok(claimed
        .into_iter()
        .map(|c| {
            let db = db.clone();
            let env = Arc::clone(env);
            tokio::spawn(async move { schedule_fire::fire_claimed(&db, &env, &c, now).await })
        })
        .collect())
}

/// `MEMORY_REPAIR_INTERVAL_MS`: daily.
const MEMORY_REPAIR_EVERY: Duration = Duration::from_hours(24);

/// `maybeRepairMemories`: the memory repair when a day has passed since the
/// last start (the first tick runs it), not awaited; a run still going
/// makes the next one a no-op.
fn maybe_repair_memories(
    db: &PgPool,
    last: &mut Option<tokio::time::Instant>,
    running: &Arc<std::sync::atomic::AtomicBool>,
    now: DateTime<Utc>,
) {
    use std::sync::atomic::Ordering;
    let due = last.is_none_or(|at| at.elapsed() >= MEMORY_REPAIR_EVERY);
    if !due || running.swap(true, Ordering::AcqRel) {
        return;
    }
    *last = Some(tokio::time::Instant::now());
    let (db, running) = (db.clone(), Arc::clone(running));
    tokio::spawn(async move {
        match octipus_memory::repair::repair_memories(&db, now.timestamp_millis()).await {
            Ok(r) if r.expired > 0 || r.merged > 0 => {
                tracing::info!(
                    expired = r.expired,
                    merged = r.merged,
                    "Memory repair: retired expired and duplicate facts"
                );
            }
            Ok(_) => {}
            Err(err) => tracing::error!(%err, "Memory repair failed"),
        }
        running.store(false, Ordering::Release);
    });
}

/// `VECTOR_INDEX_INTERVAL_MS`: daily.
const VECTOR_INDEX_EVERY: Duration = Duration::from_hours(24);

/// `maybeEnsureVectorIndexes`: the HNSW ensure when a day has passed since
/// the last start, not awaited (a build can take minutes). Unlike Node, whose
/// boot runs it and whose first cron run waits a day, the first tick runs it:
/// this is the only place a Rust-owned install runs it. Concurrent runs, here
/// or in Node's boot, are kept apart by the ensure's own `kv_store` claim.
fn maybe_ensure_vector_indexes(db: &PgPool, last: &mut Option<tokio::time::Instant>) {
    if last.is_some_and(|at| at.elapsed() < VECTOR_INDEX_EVERY) {
        return;
    }
    *last = Some(tokio::time::Instant::now());
    let db = db.clone();
    tokio::spawn(async move {
        match octipus_db::vector_indexes::ensure_vector_indexes(&db).await {
            Ok(Some(outcomes))
                if outcomes
                    .iter()
                    .any(|(_, o)| *o == octipus_db::vector_indexes::Outcome::Created) =>
            {
                let outcomes: Vec<_> = outcomes.iter().map(|(t, o)| (*t, o.as_str())).collect();
                tracing::info!(?outcomes, "Vector indexes built");
            }
            Ok(_) => {}
            Err(err) => tracing::error!(%err, "Vector index ensure failed"),
        }
    });
}

/// `startCronLoop` for the memory repair (daily), the vector index ensure (daily), the follow-up sweep
/// ([`crate::reminders::sweep`], not awaited) and the schedule hooks: a tick
/// now, then every `every` (Node: 60 s). Runs until the task is dropped.
pub async fn run_loop(db: PgPool, env: Arc<Env>, every: Duration) {
    tracing::info!(
        every_s = every.as_secs(),
        "Starting cron loop (memory repair, vector index ensure, follow-ups and schedule hooks)"
    );
    let mut interval = tokio::time::interval(every);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_repair = None;
    let mut last_vector_ensure = None;
    let repairing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    loop {
        interval.tick().await;
        let now = Utc::now();
        maybe_ensure_vector_indexes(&db, &mut last_vector_ensure);
        maybe_repair_memories(&db, &mut last_repair, &repairing, now);
        let sweep_db = db.clone();
        tokio::spawn(async move { crate::reminders::sweep(&sweep_db, now).await });
        if let Err(err) = tick(&db, &env, now).await {
            tracing::error!(%err, "Cron tick failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    async fn session_cleanup_without_native_state_is_a_noop() {
        let state = crate::AppState::new(None, None).expect("local test state");
        assert!(matches!(
            cleanup_sessions(&state, Utc::now()).await,
            Ok((0, 0))
        ));
    }

    #[test]
    fn retention_policy_fails_closed() {
        use serde_json::json;
        assert_eq!(retention_days(Some(&json!(14))), Some(14));
        assert_eq!(retention_days(Some(&json!(0))), Some(0));
        assert_eq!(retention_days(Some(&json!(3650))), Some(3650));
        for bad in [
            json!(-1),
            json!(3651),
            json!(1.5),
            json!("14"),
            json!(null),
            json!(false),
            json!([14]),
            json!({"days": 14}),
        ] {
            assert_eq!(retention_days(Some(&bad)), None, "{bad}");
        }
        assert_eq!(retention_days(None), None);
    }

    #[test]
    fn owner_switch_is_explicit() {
        assert_eq!(CronOwner::parse(None), Ok(CronOwner::Default));
        assert_eq!(CronOwner::parse(Some("")), Ok(CronOwner::Default));
        assert_eq!(CronOwner::parse(Some(" \t")), Ok(CronOwner::Default));
        assert_eq!(CronOwner::parse(Some(" rust ")), Ok(CronOwner::Rust));
        assert_eq!(CronOwner::parse(Some("off")), Ok(CronOwner::Off));
        assert_eq!(
            CronOwner::parse(Some(" node ")),
            Err("OCTIPUS_CRON_OWNER must be rust or off, not \"node\"".to_owned())
        );
        assert!(CronOwner::parse(Some("Rust")).is_err());
        assert!(CronOwner::parse(Some("on")).is_err());
    }

    #[test]
    fn one_shot_follows_js_truthiness() {
        assert!(is_one_shot(&json!({"scheduledAt": "2026-11-26T10:00:00Z"})));
        assert!(is_one_shot(
            &json!({"scheduledAt": 1, "cronExpression": ""})
        ));
        assert!(!is_one_shot(
            &json!({"scheduledAt": "x", "cronExpression": "* * * * *"})
        ));
        assert!(!is_one_shot(&json!({"scheduledAt": ""})));
        assert!(!is_one_shot(&json!({"scheduledAt": 0})));
        assert!(!is_one_shot(&json!({"scheduledAt": null})));
        assert!(is_one_shot(
            &json!({"scheduledAt": {}, "cronExpression": null})
        ));
        assert!(!is_one_shot(&json!({})));
    }
}
