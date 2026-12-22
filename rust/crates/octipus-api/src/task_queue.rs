//! The task-queue consumer of `Scheduler` (src/core/scheduler.ts): the
//! `kv_queue` topic `tasks:queue`, its events on the pub/sub channel
//! `tasks:events` and the liveness key `scheduler:heartbeat`.
//!
//! Tasks are the JSON objects Node's `Scheduler.schedule` pushes, so either
//! side can produce what the other consumes. A worker pops a due task
//! atomically ([`octipus_db::queue::pop_of_types`]), applies the missed-grace
//! window and the wake-gate, runs the handler registered for its `type`, and
//! publishes `started`/`completed`/`retried`/`failed` as Node does, retrying
//! with Node's doubling backoff.
//!
//! Unlike Node, a consumer pops only the types it has a handler for: Node pops
//! any task and drops one without a handler, while here the task stays queued
//! for a process that can run it. Ownership (plan item 3d-3): one process
//! consumes the topic. [`native_handlers`] holds the handlers of Node's task
//! types (`artifact:cleanup`, `artifact:refresh`, `artifact:agent-refresh`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat};
use octipus_db::{kv, pubsub, queue};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

pub const QUEUE: &str = "tasks:queue";
pub const EVENTS: &str = "tasks:events";
pub const HEARTBEAT_KEY: &str = "scheduler:heartbeat";
const HEARTBEAT_WRITE_INTERVAL_MS: i64 = 5_000;
const IDLE_WAIT_MAX_MS: i64 = HEARTBEAT_WRITE_INTERVAL_MS;
const IDLE_WAIT_MIN_MS: i64 = 100;
/// Deferral of a task the wake-gate skipped.
const GATE_DEFER_MS: i64 = 30_000;
pub const DEFAULT_MAX_DRIFT_SKIPS: f64 = 10.0;

/// A handler's result: `Ok(Some(v))` is the `completed` payload (`Ok(None)`:
/// none, as a handler returning `undefined`), `Err` the failure message.
pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<Option<Value>, String>> + Send>>;
/// Runs one task (the whole stored object, `payload` included).
pub type Handler = Arc<dyn Fn(Value) -> HandlerFuture + Send + Sync>;
/// Task type → handler.
pub type Handlers = HashMap<String, Handler>;

/// `Date.prototype.toISOString` of epoch milliseconds (`None`: invalid date).
fn iso(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms).map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn iso_value(ms: i64) -> Value {
    iso(ms).map_or(Value::Null, Value::String)
}

/// A JS number as `JSON.stringify` writes it: integral values without `.0`.
fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        // ponytail: exact for every safe integer, the only kind counters reach.
        #[allow(clippy::cast_possible_truncation)]
        Value::from(n as i64)
    } else {
        json!(n)
    }
}

fn number(task: &Value, key: &str) -> Option<f64> {
    task.get(key).and_then(Value::as_f64)
}

/// `new Date(value).getTime()` for a stored date (ISO string or epoch ms).
fn date_ms(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::String(s) => DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.timestamp_millis()),
        // ponytail: whole milliseconds, as Date keeps them.
        #[allow(clippy::cast_possible_truncation)]
        Value::Number(n) => n.as_f64().map(|f| f as i64),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dueness {
    NotYet,
    Due,
    Missed,
}

/// `classifyDueness`. An invalid date (`None`) compares false both ways in JS,
/// so it is due.
#[must_use]
pub fn classify_dueness(
    scheduled_at: Option<i64>,
    now: i64,
    missed_grace_ms: Option<f64>,
) -> Dueness {
    let Some(at) = scheduled_at else {
        return Dueness::Due;
    };
    if at > now {
        return Dueness::NotYet;
    }
    #[allow(clippy::cast_precision_loss)]
    let late = (now - at) as f64;
    match missed_grace_ms {
        Some(grace) if late > grace => Dueness::Missed,
        _ => Dueness::Due,
    }
}

/// A wake-gate's verdict (`WakeGateResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateResult {
    pub run: bool,
    pub reason: String,
    /// The gate could not be evaluated (drift), not a legitimate "not now".
    pub error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Run,
    Defer,
    FailClosed,
}

/// `decideWakeGate`: only drift skips count toward the cap.
#[must_use]
pub fn decide_wake_gate(
    gate: &GateResult,
    drift_skips: f64,
    max_drift_skips: f64,
) -> (GateDecision, f64) {
    if gate.run {
        return (GateDecision::Run, 0.0);
    }
    if gate.error {
        let next = drift_skips + 1.0;
        let decision = if next >= max_drift_skips {
            GateDecision::FailClosed
        } else {
            GateDecision::Defer
        };
        return (decision, next);
    }
    (GateDecision::Defer, 0.0)
}

/// Node's `setTimeout` delay: anything outside `1..=2^31-1` ms (including
/// NaN and negatives) fires after 1 ms. Stored gates can hold any JSON
/// number, so `Duration::from_secs_f64` must never see an unchecked value.
fn node_timer_delay(ms: f64) -> Duration {
    const TIMEOUT_MAX: f64 = 2_147_483_647.0;
    let ms = if (1.0..=TIMEOUT_MAX).contains(&ms) {
        ms
    } else {
        1.0
    };
    Duration::from_secs_f64(ms / 1000.0)
}

fn gate(run: bool, reason: String, error: bool) -> GateResult {
    GateResult { run, reason, error }
}

/// `evaluateWakeGate`. `tool` gates have no evaluator in this process (Node
/// registers one from its tool registry), so they read as drift.
pub async fn evaluate_wake_gate(g: &Value) -> GateResult {
    match g.get("kind").and_then(Value::as_str) {
        Some("command") => {
            let Some(cmd) = g.get("cmd").and_then(Value::as_str) else {
                return gate(
                    false,
                    "gate error: The \"cmd\" argument is missing".into(),
                    true,
                );
            };
            let timeout = number(g, "timeoutMs").unwrap_or(5000.0);
            let child = tokio::process::Command::new("sh")
                .args(["-c", cmd])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(err) => return gate(false, format!("gate error: {err}"), true),
            };
            let wait = node_timer_delay(timeout);
            let status = if let Ok(status) = tokio::time::timeout(wait, child.wait()).await {
                status
            } else {
                // Node kills the process and reports what it exits with.
                let _ = child.start_kill();
                child.wait().await
            };
            match status {
                Ok(s) if s.success() => gate(true, "command exit 0".into(), false),
                Ok(s) => {
                    let code = s
                        .code()
                        .map_or_else(|| "null".to_owned(), |c| c.to_string());
                    gate(false, format!("command exit {code}"), false)
                }
                Err(err) => gate(false, format!("gate error: {err}"), true),
            }
        }
        Some("http") => {
            let Some(url) = g.get("url").and_then(Value::as_str) else {
                return gate(false, "gate error: Invalid URL".into(), true);
            };
            let expect = number(g, "expectStatus").unwrap_or(200.0);
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build();
            let res = match client {
                Ok(c) => c.get(url).send().await,
                Err(err) => return gate(false, format!("gate error: {err}"), true),
            };
            match res {
                Ok(r) => {
                    let status = f64::from(r.status().as_u16());
                    if (status - expect).abs() < f64::EPSILON {
                        gate(true, format!("http {status}"), false)
                    } else {
                        gate(false, format!("http {status} !== {expect}"), false)
                    }
                }
                Err(err) => gate(false, format!("gate error: {err}"), true),
            }
        }
        Some("tool") => gate(false, "no tool evaluator registered".into(), true),
        _ => gate(false, "unknown gate kind".into(), true),
    }
}

/// Publish a `TaskEvent` (`{type, taskId, agentId?, payload?, timestamp}`).
async fn publish(db: &PgPool, kind: &str, task: &Value, payload: Option<Value>) {
    let mut event = Map::new();
    event.insert("type".into(), kind.into());
    event.insert(
        "taskId".into(),
        task.get("id").cloned().unwrap_or(Value::Null),
    );
    if let Some(agent) = task.get("agentId").filter(|a| !a.is_null()) {
        event.insert("agentId".into(), agent.clone());
    }
    if let Some(p) = payload {
        event.insert("payload".into(), p);
    }
    event.insert("timestamp".into(), iso_value(queue::now_ms()));
    if let Err(err) = pubsub::publish(db, EVENTS, &Value::Object(event)).await {
        tracing::warn!(%err, kind, "Task event publish failed");
    }
}

async fn push(db: &PgPool, task: &Value, scheduled_at: i64) -> Result<(), sqlx::Error> {
    #[allow(clippy::cast_possible_truncation)]
    let priority = number(task, "priority").unwrap_or(0.0) as i64;
    queue::push(db, QUEUE, task, priority, Some(scheduled_at)).await
}

/// `Scheduler.schedule` options.
#[derive(Debug, Clone, Default)]
pub struct ScheduleOptions {
    pub priority: i64,
    pub max_attempts: Option<i64>,
    pub delay_ms: i64,
    pub wake_gate: Option<Value>,
    pub missed_grace_ms: Option<i64>,
    pub max_drift_skips: Option<i64>,
}

/// `Scheduler.schedule`: queue a task in Node's shape and publish `created`.
///
/// # Errors
/// The database error, or the OS random source failing.
pub async fn schedule(
    db: &PgPool,
    agent_id: &str,
    kind: &str,
    payload: Value,
    opts: &ScheduleOptions,
) -> Result<String, String> {
    let id = octipus_security::crypto::generate_token::<16>().map_err(|e| e.to_string())?;
    let now = queue::now_ms();
    let scheduled_at = if opts.delay_ms == 0 {
        now
    } else {
        now + opts.delay_ms
    };
    let mut task = Map::new();
    task.insert("id".into(), id.clone().into());
    task.insert("agentId".into(), agent_id.into());
    task.insert("type".into(), kind.into());
    task.insert("priority".into(), opts.priority.into());
    task.insert("payload".into(), payload.clone());
    task.insert("status".into(), "pending".into());
    task.insert("createdAt".into(), iso_value(now));
    task.insert("scheduledAt".into(), iso_value(scheduled_at));
    task.insert("attempts".into(), 0.into());
    task.insert(
        "maxAttempts".into(),
        opts.max_attempts.filter(|&m| m != 0).unwrap_or(3).into(),
    );
    task.insert("backoffMs".into(), 1000.into());
    task.insert("consecutiveDriftSkips".into(), 0.into());
    task.insert(
        "maxDriftSkips".into(),
        num(opts.max_drift_skips.map_or(DEFAULT_MAX_DRIFT_SKIPS, |m| {
            #[allow(clippy::cast_precision_loss)]
            let m = m as f64;
            m
        })),
    );
    if let Some(g) = &opts.wake_gate {
        task.insert("wakeGate".into(), g.clone());
    }
    if let Some(g) = opts.missed_grace_ms {
        task.insert("missedGraceMs".into(), g.into());
    }
    let task = Value::Object(task);
    push(db, &task, scheduled_at)
        .await
        .map_err(|e| e.to_string())?;
    publish(db, "created", &task, Some(payload)).await;
    Ok(id)
}

/// Boot (`bootstrapArtifactCleanup`, `bootstrapAgentRefreshSchedules`) and
/// `scheduleArtifactRefresh`, for the process that consumes the topic.
pub use crate::routes::artifacts::tasks::{
    CleanupReport, bootstrap as bootstrap_artifact_tasks, run_cleanup as run_artifact_cleanup,
    schedule_source_refresh,
};

/// `recordArtifactView`: a view of the artifact now (what the
/// `artifact:refresh` wake-gate reads; written to `last_viewed_at` at most
/// hourly).
pub fn record_artifact_view(db: &PgPool, artifact_id: &str) {
    crate::routes::artifact_pages::record_view(db, artifact_id);
}

/// The handlers of Node's `tasks:queue` task types (registered at boot by
/// `registerArtifactCleanupHandler`, `registerArtifactRefreshHandler`,
/// `registerAgentRefreshHandler`), for [`Consumer::new`]. The agent refresh
/// handler returns once the attempt started; the run re-arms its chain.
#[must_use]
pub fn native_handlers(state: &Arc<crate::AppState>) -> Handlers {
    use crate::routes::artifacts::tasks;
    fn handler<F, Fut>(state: &Arc<crate::AppState>, run: F) -> Handler
    where
        F: Fn(Arc<crate::AppState>, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let state = Arc::clone(state);
        Arc::new(move |task| {
            let fut = run(Arc::clone(&state), task);
            Box::pin(async move { fut.await.map(|()| None) })
        })
    }
    let mut out = Handlers::new();
    out.insert(
        tasks::CLEANUP_TASK.into(),
        handler(
            state,
            |s, t| async move { tasks::handle_cleanup(&s, &t).await },
        ),
    );
    out.insert(
        tasks::REFRESH_TASK.into(),
        handler(
            state,
            |s, t| async move { tasks::handle_refresh(&s, &t).await },
        ),
    );
    out.insert(
        tasks::AGENT_TASK.into(),
        handler(state, |s, t| async move {
            drop(tasks::run_scheduled_attempt(&s, &t).await);
            Ok(())
        }),
    );
    out
}

/// One consumer: the handlers it runs and its heartbeat throttle (Node's
/// per-instance `lastHeartbeatWrite`).
pub struct Consumer {
    db: PgPool,
    handlers: Handlers,
    types: Vec<String>,
    last_heartbeat: AtomicI64,
}

impl Consumer {
    #[must_use]
    pub fn new(db: PgPool, handlers: Handlers) -> Arc<Self> {
        let mut types: Vec<String> = handlers.keys().cloned().collect();
        types.sort();
        Arc::new(Self {
            db,
            handlers,
            types,
            last_heartbeat: AtomicI64::new(0),
        })
    }

    /// `Scheduler.start(concurrency)`: run `concurrency` worker loops until
    /// the returned future is dropped or aborted.
    pub async fn run(self: Arc<Self>, concurrency: usize) {
        tracing::info!(concurrency, types = ?self.types, "Scheduler worker loop started");
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..concurrency {
            let me = Arc::clone(&self);
            set.spawn(async move { me.worker().await });
        }
        while set.join_next().await.is_some() {}
    }

    async fn worker(&self) {
        loop {
            self.maybe_write_heartbeat().await;
            match self.next_task().await {
                Ok(Some(task)) => self.process(task).await,
                Ok(None) => self.idle_wait().await,
                Err(err) => {
                    tracing::warn!(%err, "Scheduler queue pop failed");
                    self.idle_wait().await;
                }
            }
        }
    }

    /// `getNextTask`: one due task of a handled type, or `None` (nothing due,
    /// a task parked again under its due time, or one dropped as missed).
    ///
    /// # Errors
    /// The database error.
    pub async fn next_task(&self) -> Result<Option<Value>, sqlx::Error> {
        if self.types.is_empty() {
            return Ok(None);
        }
        let now = queue::now_ms();
        let Some(mut task) = queue::pop_of_types(&self.db, QUEUE, now, &self.types).await? else {
            return Ok(None);
        };
        let Some(obj) = task.as_object_mut() else {
            tracing::warn!(
                ?task,
                "Scheduler dropped a queued task that is not an object"
            );
            return Ok(None);
        };
        for (key, default) in [
            ("consecutiveDriftSkips", 0.0),
            ("maxDriftSkips", DEFAULT_MAX_DRIFT_SKIPS),
        ] {
            if obj.get(key).is_none_or(Value::is_null) {
                obj.insert(key.into(), num(default));
            }
        }
        let scheduled_at = date_ms(obj.get("scheduledAt"));
        let grace = obj.get("missedGraceMs").and_then(Value::as_f64);
        match classify_dueness(scheduled_at, queue::now_ms(), grace) {
            Dueness::NotYet => {
                // Rows queued before parking existed sort by push time.
                let at = scheduled_at.unwrap_or(now);
                push(&self.db, &task, at).await?;
                Ok(None)
            }
            Dueness::Missed => {
                let at = scheduled_at.unwrap_or(now);
                let late = queue::now_ms() - at;
                tracing::warn!(task_id = ?task.get("id"), late_ms = late, "Task skipped: overdue beyond missed-grace window");
                let payload = json!({
                    "lateMs": late,
                    "missedGraceMs": task.get("missedGraceMs").cloned().unwrap_or(Value::Null),
                    "scheduledAt": iso_value(at),
                });
                publish(&self.db, "skipped_missed", &task, Some(payload)).await;
                Ok(None)
            }
            Dueness::Due => {
                if let Some(at) = scheduled_at {
                    obj.insert("scheduledAt".into(), iso_value(at));
                }
                Ok(Some(task))
            }
        }
    }

    /// One popped task: wake-gate, start, handler, complete or fail.
    async fn process(&self, mut task: Value) {
        let kind = task
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let Some(handler) = self.handlers.get(&kind).cloned() else {
            // Unreachable: only handled types are popped.
            tracing::warn!(kind, "No handler for task type");
            return;
        };
        if let Some(g) = task.get("wakeGate").filter(|g| !g.is_null()).cloned() {
            let result = evaluate_wake_gate(&g).await;
            let drift = number(&task, "consecutiveDriftSkips").unwrap_or(0.0);
            let max = number(&task, "maxDriftSkips").unwrap_or(DEFAULT_MAX_DRIFT_SKIPS);
            let (decision, next) = decide_wake_gate(&result, drift, max);
            set(&mut task, "consecutiveDriftSkips", num(next));
            match decision {
                GateDecision::FailClosed => {
                    let reason = format!(
                        "wake-gate unevaluable {}× (last: {})",
                        num(next),
                        result.reason
                    );
                    tracing::warn!(kind, reason, "Task failed closed: wake-gate drift");
                    let payload = json!({ "error": reason, "driftSkips": num(next) });
                    publish(&self.db, "failed", &task, Some(payload)).await;
                    return;
                }
                GateDecision::Defer => {
                    tracing::info!(kind, reason = result.reason, "Task skipped by wake-gate");
                    let payload = json!({ "reason": result.reason, "drift": result.error, "driftSkips": num(next) });
                    publish(&self.db, "skipped_by_wakegate", &task, Some(payload)).await;
                    let at = queue::now_ms() + GATE_DEFER_MS;
                    set(&mut task, "scheduledAt", iso_value(at));
                    if let Err(err) = push(&self.db, &task, at).await {
                        tracing::error!(%err, kind, "Deferred task could not be queued again; it is lost");
                    }
                    return;
                }
                GateDecision::Run => {}
            }
        }
        // startTask
        set(&mut task, "status", "running".into());
        set(&mut task, "startedAt", iso_value(queue::now_ms()));
        let attempts = number(&task, "attempts").unwrap_or(0.0) + 1.0;
        set(&mut task, "attempts", num(attempts));
        publish(&self.db, "started", &task, None).await;

        match handler(task.clone()).await {
            Ok(result) => {
                set(&mut task, "status", "completed".into());
                publish(&self.db, "completed", &task, result).await;
            }
            Err(error) => self.fail(task, attempts, error).await,
        }
    }

    /// `failTask` / `retryTask`.
    async fn fail(&self, mut task: Value, attempts: f64, error: String) {
        let max = number(&task, "maxAttempts").unwrap_or(f64::NAN);
        if attempts < max {
            let backoff =
                number(&task, "backoffMs").unwrap_or(f64::NAN) * 2f64.powf(attempts - 1.0);
            #[allow(clippy::cast_possible_truncation)]
            let at = queue::now_ms() + backoff as i64;
            set(&mut task, "status", "pending".into());
            set(&mut task, "scheduledAt", iso_value(at));
            set(&mut task, "backoffMs", num(backoff));
            if let Err(err) = push(&self.db, &task, at).await {
                tracing::error!(%err, "Retried task could not be queued again; it is lost");
                return;
            }
            let payload =
                json!({ "error": error, "nextAttempt": iso_value(at), "attempt": num(attempts) });
            publish(&self.db, "retried", &task, Some(payload)).await;
            return;
        }
        tracing::warn!(task_id = ?task.get("id"), error, attempts, "Task failed");
        set(&mut task, "status", "failed".into());
        publish(&self.db, "failed", &task, Some(json!({ "error": error }))).await;
    }

    /// `idleWait`: until the earliest handled task is due, at most 5 s.
    async fn idle_wait(&self) {
        let mut delay = IDLE_WAIT_MAX_MS;
        match queue::peek_of_types(&self.db, QUEUE, &self.types).await {
            Ok(head) => {
                if let Some(at) = date_ms(head.as_ref().and_then(|h| h.get("scheduledAt"))) {
                    delay = (at - queue::now_ms()).clamp(IDLE_WAIT_MIN_MS, IDLE_WAIT_MAX_MS);
                }
            }
            Err(err) => tracing::warn!(%err, "Scheduler queue peek failed"),
        }
        tokio::time::sleep(Duration::from_millis(delay.unsigned_abs())).await;
    }

    /// `maybeWriteHeartbeat`: `scheduler:heartbeat` = epoch ms, at most every 5 s.
    async fn maybe_write_heartbeat(&self) {
        let now = queue::now_ms();
        let last = self.last_heartbeat.load(Ordering::Relaxed);
        if now - last < HEARTBEAT_WRITE_INTERVAL_MS
            || self
                .last_heartbeat
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        if let Err(err) = kv::set(&self.db, HEARTBEAT_KEY, &now.to_string(), 0).await {
            tracing::warn!(%err, "Scheduler heartbeat write failed");
        }
    }
}

fn set(task: &mut Value, key: &str, value: Value) {
    if let Some(obj) = task.as_object_mut() {
        obj.insert(key.into(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dueness_follows_classify_dueness() {
        assert_eq!(classify_dueness(Some(11), 10, None), Dueness::NotYet);
        assert_eq!(classify_dueness(Some(10), 10, Some(0.0)), Dueness::Due);
        assert_eq!(classify_dueness(Some(0), 10, None), Dueness::Due);
        assert_eq!(classify_dueness(Some(0), 10, Some(10.0)), Dueness::Due);
        assert_eq!(classify_dueness(Some(0), 10, Some(9.0)), Dueness::Missed);
        assert_eq!(classify_dueness(None, 10, Some(0.0)), Dueness::Due);
    }

    #[test]
    fn only_drift_counts_toward_the_cap() {
        let ok = gate(true, String::new(), false);
        let skip = gate(false, String::new(), false);
        let drift = gate(false, String::new(), true);
        assert_eq!(decide_wake_gate(&ok, 5.0, 10.0), (GateDecision::Run, 0.0));
        assert_eq!(
            decide_wake_gate(&skip, 5.0, 10.0),
            (GateDecision::Defer, 0.0)
        );
        assert_eq!(
            decide_wake_gate(&drift, 8.0, 10.0),
            (GateDecision::Defer, 9.0)
        );
        assert_eq!(
            decide_wake_gate(&drift, 9.0, 10.0),
            (GateDecision::FailClosed, 10.0)
        );
    }

    #[test]
    fn numbers_and_dates_serialize_like_js() {
        assert_eq!(num(2.0).to_string(), "2");
        assert_eq!(num(1.5).to_string(), "1.5");
        assert_eq!(iso(0).as_deref(), Some("1970-01-01T00:00:00.000Z"));
        assert_eq!(
            date_ms(Some(&json!("2026-11-26T10:00:00.123Z"))),
            Some(1_795_687_200_123)
        );
        assert_eq!(date_ms(Some(&json!(5))), Some(5));
        assert_eq!(date_ms(Some(&json!("nope"))), None);
    }

    #[test]
    fn gate_timeouts_follow_node_set_timeout_bounds() {
        let ms = |v: f64| node_timer_delay(v).as_secs_f64() * 1000.0;
        for out_of_range in [1e308, 2_147_483_648.0, 0.0, 0.5, -1.0, f64::NAN] {
            assert!((ms(out_of_range) - 1.0).abs() < 1e-9, "{out_of_range}");
        }
        assert!((ms(5000.0) - 5000.0).abs() < 1e-6);
        assert!((ms(2_147_483_647.0) - 2_147_483_647.0).abs() < 1e-3);
    }

    #[tokio::test]
    async fn gates_evaluate_like_node() {
        let run = evaluate_wake_gate(&json!({"kind": "command", "cmd": "true"})).await;
        assert_eq!(run, gate(true, "command exit 0".into(), false));
        let skip = evaluate_wake_gate(&json!({"kind": "command", "cmd": "exit 3"})).await;
        assert_eq!(skip, gate(false, "command exit 3".into(), false));
        let tool =
            evaluate_wake_gate(&json!({"kind": "tool", "toolName": "x", "params": {}})).await;
        assert!(tool.error && !tool.run);
        assert!(evaluate_wake_gate(&json!({"kind": "?"})).await.error);
    }
}
