//! The plugin parts of Node's cron tick (`processCronTick`,
//! src/core/cron-runner.ts): package schedules
//! (src/plugins/packages/contributions/schedules.ts, `runDuePluginSchedules`),
//! the daily update check (`maybeRunUpdateCheck`) and the revocation
//! catch-up with its hourly freshness check (`maybeRunRevocationTick`,
//! src/plugins/packages/marketplace-updates.ts).
//!
//! The cron owner calls all three every minute, not awaited by the tick.
//! Schedules bind through [`bind_schedule`] (the contributions binder) and
//! run as the installing admin, unattended: a `read` tool runs, a `write`
//! only where that admin's permission rules allow it (an ASK is refused,
//! nobody to ask), an `external` one never. Each due minute is claimed once
//! across instances (`plugin-schedule:<pkg>:<id>:<minute>` in the key-value
//! store); a failure is logged and recorded on the package's row
//! (`plugin-contrib-runs:<pkg>`).

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use chrono::{DateTime, SecondsFormat, Utc};
use octipus_db::kv;
use octipus_plugins::contributions::Disposer;
use octipus_plugins::manifest::{CronSpec, cron_matches, parse_cron};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;

/// `MAX_CONCURRENT_RUNS`.
pub const MAX_CONCURRENT_RUNS: usize = 4;
/// How far back a late tick still fires a missed minute.
const CATCH_UP_MINUTES: i64 = 5;
const CLAIM_TTL_SECONDS: i64 = 2 * 24 * 3600;
const STATUS_PREFIX: &str = "plugin-contrib-runs:";
const STATUS_TTL_SECONDS: i64 = 30 * 24 * 3600;
const MAX_ERROR_CHARS: usize = 500;
const MAX_RESULT_CHARS: usize = 8_000;
/// `UPDATE_CHECK_INTERVAL_MS`: the update check runs at most daily per process.
pub const UPDATE_CHECK_INTERVAL_MS: i64 = 24 * 60 * 60_000;
/// `FRESHNESS_CHECK_INTERVAL_MS`.
pub const FRESHNESS_CHECK_INTERVAL_MS: i64 = 60 * 60_000;

/// One bound schedule (`BoundSchedule`).
#[derive(Debug, Clone)]
struct Bound {
    pkg: String,
    id: String,
    tool: String,
    input: Value,
    spec: CronSpec,
    /// The admin it runs as; `None` when the installer is gone.
    actor: Option<String>,
    /// Which binding this is, so a stale disposer leaves a newer one alone.
    token: u64,
}

/// Bound schedules in binding order (Node's `Map`).
static SCHEDULES: LazyLock<Mutex<Vec<Bound>>> = LazyLock::new(Mutex::default);
static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
static NEXT_TOKEN: AtomicI64 = AtomicI64::new(1);
/// `lastTickMinute` (`i64::MIN`: none yet).
static LAST_TICK_MINUTE: AtomicI64 = AtomicI64::new(i64::MIN);

fn key_of(pkg: &str, id: &str) -> String {
    format!("{pkg}\n{id}")
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `bindSchedule`: bind one schedule declaration (`{id, cron, tool,
/// input?}`) of `pkg`, run as `actor`; the disposer unbinds it. A cron
/// expression that does not parse binds nothing (the manifest check
/// refuses it at install).
#[must_use = "Keep the disposer so the schedule can be cancelled"]
pub fn bind_schedule(pkg: &str, decl: &Value, actor: Option<&str>) -> Disposer {
    let s = |k: &str| decl[k].as_str().unwrap_or_default().to_owned();
    let spec = match parse_cron(&s("cron")) {
        Ok(spec) => spec,
        Err(problem) => {
            tracing::warn!(
                pkg,
                schedule = s("id"),
                problem,
                "Plugin schedule not bound: its cron does not parse"
            );
            return Box::new(|| {});
        }
    };
    #[allow(clippy::cast_sign_loss)] // a positive counter
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed) as u64;
    let entry = Bound {
        pkg: pkg.to_owned(),
        id: s("id"),
        tool: s("tool"),
        input: decl
            .get("input")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!({})),
        spec,
        actor: actor.map(str::to_owned),
        token,
    };
    let key = key_of(&entry.pkg, &entry.id);
    {
        let mut all = lock(&SCHEDULES);
        // `Map.set` of an existing key keeps its place.
        match all.iter_mut().find(|b| key_of(&b.pkg, &b.id) == key) {
            Some(slot) => *slot = entry,
            None => all.push(entry),
        }
    }
    Box::new(move || {
        lock(&SCHEDULES).retain(|b| !(key_of(&b.pkg, &b.id) == key && b.token == token));
    })
}

/// `recordRun`: the last run of `key` (`schedule:<id>`) on the package's
/// row, shared through the key-value store. Never fails.
pub async fn record_run(db: &PgPool, pkg: &str, key: &str, ok: bool, error: Option<&str>) {
    // ponytail: one lock per process orders this read-modify-write; two
    // instances can still interleave (as in Node), a row lock if that matters.
    static WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let run = json!({
        "at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "ok": ok,
        "error": error.map(|e| e.chars().take(MAX_ERROR_CHARS).collect::<String>()),
    });
    let store = format!("{STATUS_PREFIX}{pkg}");
    let _order = WRITE.lock().await;
    let shared = match kv::get(db, &store).await {
        Ok(Some(raw)) => serde_json::from_str::<Map<String, Value>>(&raw).unwrap_or_default(),
        Ok(None) => Map::new(),
        Err(err) => {
            tracing::debug!(%err, pkg, "Plugin contribution status not shared");
            return;
        }
    };
    let mut runs = shared;
    runs.insert(key.to_owned(), run);
    if let Err(err) = kv::set(
        db,
        &store,
        &Value::Object(runs).to_string(),
        STATUS_TTL_SECONDS,
    )
    .await
    {
        tracing::debug!(%err, pkg, "Plugin contribution status not shared");
    }
}

/// The plugin tool call a schedule makes: `(pkg, tool, input, actor)` →
/// the MCP result, or the error that stopped it.
pub type ToolCall = Arc<
    dyn Fn(
            String,
            String,
            Value,
            String,
        ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>
        + Send
        + Sync,
>;

/// `callPluginTool` through the bridge's authorization, unattended.
fn bridge_call(state: &Arc<AppState>) -> ToolCall {
    let state = Arc::clone(state);
    Arc::new(move |pkg, tool, input, actor| {
        let state = Arc::clone(&state);
        Box::pin(async move {
            crate::routes::plugin_pages::call_unattended(&state, &pkg, &tool, &input, &actor).await
        })
    })
}

/// `resultText`: the joined text parts (at most 8000 chars) and `isError`.
fn result_text(result: &Value) -> (String, bool) {
    let is_error = result.get("isError") == Some(&Value::Bool(true));
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
                .chars()
                .take(MAX_RESULT_CHARS)
                .collect()
        })
        .unwrap_or_default();
    (text, is_error)
}

/// `runSchedule`: one schedule now, as its actor. Never fails.
async fn run_schedule(db: &PgPool, entry: &Bound, call: &ToolCall) {
    let run_key = format!("schedule:{}", entry.id);
    let Some(actor) = &entry.actor else {
        record_run(db, &entry.pkg, &run_key, false, Some("Not run: the admin who installed the package no longer exists; reinstall or upgrade it as an admin")).await;
        return;
    };
    // Read on every run: an installer who is no longer an active admin stops the schedules.
    let admin = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id::text = $1 AND is_active AND is_admin)",
    )
    .bind(actor)
    .fetch_one(db)
    .await;
    match admin {
        Ok(true) => {}
        Ok(false) => {
            record_run(db, &entry.pkg, &run_key, false, Some("Not run: the admin who installed the package is no longer an active admin; reinstall or upgrade it as an admin")).await;
            return;
        }
        Err(err) => {
            tracing::warn!(%err, pkg = entry.pkg, schedule = entry.id, "Plugin schedule failed");
            record_run(db, &entry.pkg, &run_key, false, Some(&err.to_string())).await;
            return;
        }
    }
    match call(
        entry.pkg.clone(),
        entry.tool.clone(),
        entry.input.clone(),
        actor.clone(),
    )
    .await
    {
        Ok(result) => {
            let (text, is_error) = result_text(&result);
            if is_error {
                tracing::warn!(
                    pkg = entry.pkg,
                    schedule = entry.id,
                    text,
                    "Plugin schedule: the tool reported an error"
                );
                let error = if text.is_empty() {
                    "The tool reported an error"
                } else {
                    &text
                };
                record_run(db, &entry.pkg, &run_key, false, Some(error)).await;
            } else {
                record_run(db, &entry.pkg, &run_key, true, None).await;
            }
        }
        Err(err) => {
            tracing::warn!(
                err,
                pkg = entry.pkg,
                schedule = entry.id,
                "Plugin schedule failed"
            );
            record_run(db, &entry.pkg, &run_key, false, Some(&err)).await;
        }
    }
}

/// `claim`: the minute of a schedule, once across instances.
async fn claim(db: &PgPool, pkg: &str, id: &str, minute: &str) -> bool {
    match kv::set_if_absent(
        db,
        &format!("plugin-schedule:{pkg}:{id}:{minute}"),
        "1",
        CLAIM_TTL_SECONDS,
    )
    .await
    {
        Ok(claimed) => claimed,
        Err(err) => {
            // No shared store: this process is the only runner, as Node's fallback.
            tracing::debug!(%err, pkg, id, "Plugin schedule claim without a store; running locally");
            true
        }
    }
}

/// `runDuePluginSchedules(now)`: start every bound schedule due in a minute
/// since the last tick (at most 5 back), claimed once across instances.
/// Call every minute; do not await the returned runs.
pub async fn run_due_plugin_schedules(
    state: &Arc<AppState>,
    now: DateTime<Utc>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let Ok(db) = state.db().cloned() else {
        return Vec::new();
    };
    run_due_plugin_schedules_with(&db, now, &bridge_call(state)).await
}

/// [`run_due_plugin_schedules`] with the tool call given (tests: a fake).
pub async fn run_due_plugin_schedules_with(
    db: &PgPool,
    now: DateTime<Utc>,
    call: &ToolCall,
) -> Vec<tokio::task::JoinHandle<()>> {
    let current = now.timestamp().div_euclid(60);
    let last = LAST_TICK_MINUTE.swap(current, Ordering::SeqCst);
    let from = if last == i64::MIN {
        current
    } else {
        (last + 1).max(current - CATCH_UP_MINUTES + 1)
    };
    let entries = lock(&SCHEDULES).clone();
    let mut started = Vec::new();
    for entry in entries {
        let key = key_of(&entry.pkg, &entry.id);
        let run_key = format!("schedule:{}", entry.id);
        for m in from..=current {
            let Some(minute) = DateTime::from_timestamp(m * 60, 0) else {
                continue;
            };
            if !cron_matches(&entry.spec, minute) {
                continue;
            }
            let iso = minute.to_rfc3339_opts(SecondsFormat::Millis, true);
            let (busy, full) = {
                let running = lock(&RUNNING);
                (running.contains(&key), running.len() >= MAX_CONCURRENT_RUNS)
            };
            if busy {
                record_run(
                    db,
                    &entry.pkg,
                    &run_key,
                    false,
                    Some(&format!("Skipped {iso}: the previous run is still going")),
                )
                .await;
                continue;
            }
            if full {
                record_run(
                    db,
                    &entry.pkg,
                    &run_key,
                    false,
                    Some(&format!(
                        "Skipped {iso}: {MAX_CONCURRENT_RUNS} plugin schedules already running"
                    )),
                )
                .await;
                continue;
            }
            if !claim(db, &entry.pkg, &entry.id, &iso).await {
                continue;
            }
            lock(&RUNNING).insert(key.clone());
            let (db, entry, call, key) = (db.clone(), entry.clone(), Arc::clone(call), key.clone());
            started.push(tokio::spawn(async move {
                run_schedule(&db, &entry, &call).await;
                lock(&RUNNING).remove(&key);
            }));
        }
    }
    started
}

/// `_resetScheduleClockForTesting`: forget the last tick.
pub fn reset_schedule_clock() {
    LAST_TICK_MINUTE.store(i64::MIN, Ordering::SeqCst);
}

static UPDATE_LAST_RUN: AtomicI64 = AtomicI64::new(0);
static UPDATE_RUNNING: AtomicBool = AtomicBool::new(false);
static TICK_RUNNING: AtomicBool = AtomicBool::new(false);
static LAST_FRESHNESS: AtomicI64 = AtomicI64::new(0);

/// `maybeRunUpdateCheck(now)`: at most once a day per process, notify the
/// admins of each new version from a package's own source (once per name
/// and version across instances, `plugin_update_notices`). Never fails.
/// Returns whether the check ran (tests).
pub async fn maybe_run_update_check(state: &Arc<AppState>, now: DateTime<Utc>) -> bool {
    let now = now.timestamp_millis();
    if now - UPDATE_LAST_RUN.load(Ordering::SeqCst) < UPDATE_CHECK_INTERVAL_MS
        || UPDATE_RUNNING.swap(true, Ordering::SeqCst)
    {
        return false;
    }
    UPDATE_LAST_RUN.store(now, Ordering::SeqCst);
    match crate::routes::plugin_market::ticks::update_check(state).await {
        Ok(sent) if sent > 0 => tracing::info!(sent, "plugin updates: admins notified"),
        Ok(_) => {}
        Err(err) => tracing::error!(err, "plugin updates: the daily check failed"),
    }
    UPDATE_RUNNING.store(false, Ordering::SeqCst);
    true
}

/// `notifyUpdates(updates)` for updates in `listUpdates`' shape: how many
/// were new (tests and the admin route's "check now").
///
/// # Errors
/// A database failure.
pub async fn notify_updates(db: &PgPool, updates: &[Value]) -> Result<usize, sqlx::Error> {
    crate::routes::plugin_market::ticks::notify_updates(db, updates).await
}

/// `maybeRunRevocationTick(now)`: every tick, apply the revocations another
/// instance stored, and hourly tell the admins when the marketplace's last
/// accepted index or keys.json is more than 7 days old. A tick still
/// running makes this a no-op. Never fails. Returns whether the freshness
/// check ran (tests).
pub async fn maybe_run_revocation_tick(state: &Arc<AppState>, now: DateTime<Utc>) -> bool {
    if TICK_RUNNING.swap(true, Ordering::SeqCst) {
        return false;
    }
    let now = now.timestamp_millis();
    let freshness = now - LAST_FRESHNESS.load(Ordering::SeqCst) >= FRESHNESS_CHECK_INTERVAL_MS;
    if freshness {
        LAST_FRESHNESS.store(now, Ordering::SeqCst);
    }
    if let Err(err) =
        crate::routes::plugin_market::ticks::revocation_tick(state, now, freshness).await
    {
        tracing::error!(err, "plugin marketplace: the revocation catch-up failed");
    }
    TICK_RUNNING.store(false, Ordering::SeqCst);
    freshness
}

/// `_resetUpdateCheck` (tests).
pub fn reset_update_check() {
    UPDATE_LAST_RUN.store(0, Ordering::SeqCst);
    UPDATE_RUNNING.store(false, Ordering::SeqCst);
    TICK_RUNNING.store(false, Ordering::SeqCst);
    LAST_FRESHNESS.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_text_joins_text_parts() {
        let r = json!({"isError": true, "content": [{"type": "text", "text": "a"}, {"type": "image"}, {"type": "text", "text": "b"}]});
        assert_eq!(result_text(&r), ("a\nb".into(), true));
        assert_eq!(result_text(&json!({})), (String::new(), false));
    }
}
