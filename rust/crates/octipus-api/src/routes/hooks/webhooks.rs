//! The inbound webhooks: `POST /api/webhooks/{path}` (src/api/routes/webhooks.ts,
//! HMAC-SHA256 `X-Hub-Signature-256` per hook) and `POST
//! /api/hooks/incoming/{hookId}` (src/api/routes/webhook-incoming.ts, the
//! hook's secret as a bearer token or `X-Webhook-Secret`), over
//! src/hooks/webhook-delivery.ts: signature checks over the raw bytes,
//! delivery-id idempotency on the shared `kv_store`, and the bounded run
//! queue (FIFO per hook, fair across users) that fires the accepted hooks in
//! the background through the scheduler's hook pipeline.
//!
//! Both routes are public (`pipeline::guards`): the hook's secret is the
//! authentication.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, post};
use chrono::Utc;
use hmac::{Hmac, Mac};
use octipus_core::config::Env;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use subtle::ConstantTimeEq;
use tokio::sync::Notify;

use crate::cron::{DueHook, truthy};
use crate::pipeline::Failure;
use crate::pipeline::workspace::is_uuid;
use crate::schedule_fire::{self, Fire};
use crate::{AppState, NativeRoute};

/// How long a finished delivery id is remembered per hook.
const DELIVERY_DONE_TTL: i64 = 24 * 60 * 60;
/// How long a claimed, unfinished delivery id is held (renewed while queued).
const DELIVERY_IN_PROGRESS_TTL: i64 = 15 * 60;
const LRU_MAX_ENTRIES: usize = 10_000;
/// Seconds a sender is asked to wait when a run queue is full (503).
const RETRY_AFTER_SECONDS: u64 = 30;
/// How often queued runs have their claims renewed.
const QUEUE_REFRESH_INTERVAL: Duration = Duration::from_mins(5);

/// `DELIVERY_ID_HEADERS`, most specific first.
const DELIVERY_ID_HEADERS: [&str; 9] = [
    "x-github-delivery",
    "x-gitea-delivery",
    "x-gogs-delivery",
    "x-gitlab-event-uuid",
    "x-gitlab-webhook-uuid",
    "svix-id",
    "webhook-id",
    "idempotency-key",
    "x-idempotency-key",
];

fn sha256_hex(s: &str) -> String {
    octipus_security::crypto::sha256_hex(s.as_bytes())
}

/// `secureCompare`: SHA-256 both, compare in constant time.
fn secure_compare(a: &str, b: &str) -> bool {
    Sha256::digest(a).ct_eq(&Sha256::digest(b)).into()
}

/// `verifyHmacSha256(rawBody, secret, header)`: `sha256=<64 hex>` over the
/// exact request bytes, compared in constant time.
pub(crate) fn verify_hmac_sha256(raw: &[u8], secret: &str, signature: Option<&str>) -> bool {
    let Some((algo, hex)) = signature.and_then(|s| s.split_once('=')) else {
        return false;
    };
    let hex = octipus_models::js::trim(hex);
    if !octipus_models::js::trim(algo).eq_ignore_ascii_case("sha256")
        || hex.len() != 64
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return false;
    }
    let received: Vec<u8> = (0..32)
        .filter_map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
        .collect();
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(raw);
    mac.verify_slice(&received).is_ok()
}

/// `getDeliveryId(headers)`: the sender's delivery id, if any.
fn delivery_id(headers: &HeaderMap) -> Option<String> {
    DELIVERY_ID_HEADERS.iter().find_map(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .map(octipus_models::js::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    })
}

// ── idempotency ──────────────────────────────────────────────────────────
//
// The shared kv store is the authority whenever it is reachable; the
// in-process map is consulted only when the store errors.

/// Delivery keys seen while the store errors, with their expiry.
// ponytail: a capped map evicting the soonest-expiring entry (O(n) at the
// cap); Node uses an LRU. Replace if the store is ever down under a flood.
static FALLBACK: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);

fn fallback() -> MutexGuard<'static, HashMap<String, Instant>> {
    FALLBACK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fallback_has(key: &str) -> bool {
    fallback().get(key).is_some_and(|at| *at > Instant::now())
}

fn fallback_set(key: &str, ttl: i64) {
    let mut map = fallback();
    let now = Instant::now();
    map.retain(|_, at| *at > now);
    if map.len() >= LRU_MAX_ENTRIES
        && let Some(oldest) = map
            .iter()
            .min_by_key(|(_, at)| **at)
            .map(|(k, _)| k.clone())
    {
        map.remove(&oldest);
    }
    map.insert(
        key.to_owned(),
        now + Duration::from_secs(ttl.unsigned_abs()),
    );
}

/// `dedupeKey(hookId, deliveryId)`.
fn dedupe_key(hook: &str, delivery: &str) -> String {
    format!("webhook-delivery:{hook}:{}", sha256_hex(delivery))
}

/// `claimDelivery`: the claim token for the first delivery with this id,
/// `None` for a duplicate. Only after the delivery was authenticated.
async fn claim_delivery(db: &PgPool, hook: &str, delivery: &str) -> Option<String> {
    let key = dedupe_key(hook, delivery);
    let token = format!("in_progress:{}", uuid::Uuid::new_v4());
    match octipus_db::kv::set_if_absent(db, &key, &token, DELIVERY_IN_PROGRESS_TTL).await {
        Ok(claimed) => claimed.then_some(token),
        Err(err) => {
            tracing::warn!(%err, hook_id = hook, "Webhook dedupe store unavailable; using in-process dedupe only");
            if fallback_has(&key) {
                return None;
            }
            fallback_set(&key, DELIVERY_IN_PROGRESS_TTL);
            Some(token)
        }
    }
}

/// `completeDelivery`: an action ran, so a redelivery is dropped.
async fn complete_delivery(db: &PgPool, hook: &str, delivery: &str) {
    let key = dedupe_key(hook, delivery);
    if let Err(err) = octipus_db::kv::set(db, &key, "done", DELIVERY_DONE_TTL).await {
        tracing::warn!(%err, hook_id = hook, "Webhook dedupe store unavailable while completing a delivery");
        fallback_set(&key, DELIVERY_DONE_TTL);
    }
}

/// `releaseDelivery`: nothing ran, so a redelivery may try again.
async fn release_delivery(db: &PgPool, hook: &str, delivery: &str) {
    let key = dedupe_key(hook, delivery);
    fallback().remove(&key);
    if let Err(err) = octipus_db::kv::delete(db, &key).await {
        tracing::warn!(%err, hook_id = hook, "Webhook dedupe store unavailable while releasing a delivery");
    }
}

/// `refreshDelivery`: renew this claim's own marker; `false` when another
/// delivery took it or it is already done.
async fn refresh_delivery(db: &PgPool, hook: &str, delivery: &str, token: &str) -> bool {
    let key = dedupe_key(hook, delivery);
    match octipus_db::kv::set_if_absent_or_equal(db, &key, token, DELIVERY_IN_PROGRESS_TTL).await {
        Ok(ok) => ok,
        Err(err) => {
            tracing::warn!(%err, hook_id = hook, "Webhook dedupe store unavailable while refreshing a delivery");
            fallback_set(&key, DELIVERY_IN_PROGRESS_TTL);
            true
        }
    }
}

// ── one hook run ─────────────────────────────────────────────────────────

/// `WebhookRun` plus its claim: one verified hook of one delivery.
struct WebhookRun {
    db: PgPool,
    env: Arc<Env>,
    hook: DueHook,
    /// `event.data.hookId`.
    target: Option<String>,
    ctx: Value,
    delivery: Option<String>,
    claim: Option<String>,
    /// Stored as the trigger context of a failure row.
    failure_ctx: Value,
}

impl WebhookRun {
    /// `onStart` / `onRefresh`: keep the claim alive; `false` skips the run.
    async fn refresh(&self) -> bool {
        match (&self.delivery, &self.claim) {
            (Some(d), Some(t)) => refresh_delivery(&self.db, &self.hook.id, d, t).await,
            _ => true,
        }
    }

    /// `onDrop`.
    async fn release(&self) {
        if let Some(d) = &self.delivery {
            release_delivery(&self.db, &self.hook.id, d).await;
        }
    }

    /// `fireWebhookHook(run)`: fire the hook, then settle the claim.
    async fn fire(&self) {
        let started = Utc::now().timestamp_millis();
        let fire = Fire {
            trigger_type: "webhook",
            manual_test: false,
        };
        let fired = schedule_fire::trigger_by_id(
            &self.db,
            &self.env,
            &self.hook.id,
            fire,
            self.target.as_deref(),
            &self.ctx,
            Utc::now(),
        )
        .await;
        match fired {
            Err(err) => {
                // No action started: release, and log the failure here.
                self.release().await;
                schedule_fire::log_execution(
                    &self.db,
                    &self.hook,
                    fire,
                    "error",
                    None,
                    Some(&err.to_string()),
                    Utc::now().timestamp_millis() - started,
                    &self.failure_ctx,
                )
                .await;
                tracing::error!(%err, hook_id = %self.hook.id, delivery_id = ?self.delivery, "Background webhook processing failed");
            }
            Ok(None) => {
                self.release().await;
                tracing::info!(hook_id = %self.hook.id, delivery_id = ?self.delivery, "Webhook hook skipped");
            }
            Ok(Some((_, result))) => {
                if let Some(d) = &self.delivery {
                    complete_delivery(&self.db, &self.hook.id, d).await;
                }
                tracing::info!(
                    hook_id = %self.hook.id, hook_name = %self.hook.name, delivery_id = ?self.delivery,
                    succeeded = u8::from(result.success), failed = u8::from(!result.success),
                    "Webhook processed"
                );
            }
        }
    }
}

// ── run queue ────────────────────────────────────────────────────────────
//
// Accepted deliveries are queued, never refused for being busy: per hook at
// most `per_hook` run (FIFO), per user `per_user`, `global` in all, handed
// out to the user with the fewest runs in progress, ties round-robin. Only
// the queue bounds turn a delivery away (503), before its id is claimed.

#[derive(Clone, Copy)]
struct Limits {
    per_hook: usize,
    per_user: usize,
    global: usize,
    hook_pending: usize,
    user_pending: usize,
}

const DEFAULT_LIMITS: Limits = Limits {
    per_hook: 2,
    per_user: 4,
    global: 20,
    hook_pending: 50,
    user_pending: 200,
};

struct Job {
    id: u64,
    hook_id: String,
    user_id: String,
    run: WebhookRun,
}

struct Queue {
    limits: Limits,
    /// Queued + reserved runs.
    hook_pending: HashMap<String, usize>,
    user_pending: HashMap<String, usize>,
    hook_running: HashMap<String, usize>,
    user_running: HashMap<String, usize>,
    global_running: usize,
    user_queues: HashMap<String, VecDeque<Job>>,
    user_order: Vec<String>,
    rr_next: usize,
    accepting: bool,
    refreshing: bool,
}

static QUEUE: LazyLock<Mutex<Queue>> = LazyLock::new(|| {
    Mutex::new(Queue {
        limits: DEFAULT_LIMITS,
        hook_pending: HashMap::new(),
        user_pending: HashMap::new(),
        hook_running: HashMap::new(),
        user_running: HashMap::new(),
        global_running: 0,
        user_queues: HashMap::new(),
        user_order: Vec::new(),
        rr_next: 0,
        accepting: true,
        refreshing: false,
    })
});
static IDLE: LazyLock<Notify> = LazyLock::new(Notify::new);
static JOB_IDS: AtomicU64 = AtomicU64::new(0);

fn queue() -> MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn inc(m: &mut HashMap<String, usize>, k: &str) {
    *m.entry(k.to_owned()).or_default() += 1;
}

fn dec(m: &mut HashMap<String, usize>, k: &str) {
    if let Some(v) = m.get_mut(k) {
        *v = v.saturating_sub(1);
        if *v == 0 {
            m.remove(k);
        }
    }
}

fn count(m: &HashMap<String, usize>, k: &str) -> usize {
    m.get(k).copied().unwrap_or(0)
}

/// Room for one run, reserved by [`reserve`]. Unused, it gives the room back.
struct Ticket {
    hook_id: String,
    user_id: String,
    used: bool,
}

impl Ticket {
    /// Queue the run this ticket reserved room for; `false` when shutdown
    /// began meanwhile (the run was dropped and its claim released).
    fn submit(mut self, run: WebhookRun) -> bool {
        self.used = true;
        let mut q = queue();
        if !q.accepting {
            dec(&mut q.hook_pending, &self.hook_id);
            dec(&mut q.user_pending, &self.user_id);
            drop(q);
            IDLE.notify_waiters();
            tokio::spawn(async move { run.release().await });
            return false;
        }
        let job = Job {
            id: JOB_IDS.fetch_add(1, Ordering::Relaxed),
            hook_id: self.hook_id.clone(),
            user_id: self.user_id.clone(),
            run,
        };
        if !q.user_order.contains(&self.user_id) {
            q.user_order.push(self.user_id.clone());
        }
        q.user_queues
            .entry(self.user_id.clone())
            .or_default()
            .push_back(job);
        if !q.refreshing {
            q.refreshing = true;
            tokio::spawn(refresh_loop());
        }
        let start = pump(&mut q);
        drop(q);
        start.into_iter().for_each(spawn_job);
        true
    }
}

impl Drop for Ticket {
    /// `cancel()`: give the reserved room back.
    fn drop(&mut self) {
        if self.used {
            return;
        }
        let mut q = queue();
        dec(&mut q.hook_pending, &self.hook_id);
        dec(&mut q.user_pending, &self.user_id);
        drop(q);
        IDLE.notify_waiters();
    }
}

/// `reserveQueueSlots(items)`: room for one run per `(hook, user)`, all or
/// nothing; `None` (answer 503) past a bound or while shutting down.
fn reserve(items: &[(&str, &str)]) -> Option<Vec<Ticket>> {
    let mut q = queue();
    if !q.accepting {
        return None;
    }
    let mut per_hook: HashMap<String, usize> = HashMap::new();
    let mut per_user: HashMap<String, usize> = HashMap::new();
    for (h, u) in items {
        inc(&mut per_hook, h);
        inc(&mut per_user, u);
    }
    let limits = q.limits;
    if per_hook
        .iter()
        .any(|(h, n)| count(&q.hook_pending, h) + n > limits.hook_pending)
        || per_user
            .iter()
            .any(|(u, n)| count(&q.user_pending, u) + n > limits.user_pending)
    {
        return None;
    }
    Some(
        items
            .iter()
            .map(|(h, u)| {
                inc(&mut q.hook_pending, h);
                inc(&mut q.user_pending, u);
                Ticket {
                    hook_id: (*h).to_owned(),
                    user_id: (*u).to_owned(),
                    used: false,
                }
            })
            .collect(),
    )
}

/// Index of the first queued job of `user` that may start now.
fn runnable(q: &Queue, user: &str) -> Option<usize> {
    if count(&q.user_running, user) >= q.limits.per_user {
        return None;
    }
    let mut blocked: Vec<&str> = Vec::new();
    for (i, job) in q.user_queues.get(user)?.iter().enumerate() {
        if blocked.contains(&job.hook_id.as_str()) {
            continue;
        }
        if count(&q.hook_running, &job.hook_id) >= q.limits.per_hook {
            // Per-hook FIFO: nothing later for this hook jumps ahead.
            blocked.push(&job.hook_id);
            continue;
        }
        return Some(i);
    }
    None
}

fn remove_user(q: &mut Queue, user: &str) {
    q.user_queues.remove(user);
    let Some(idx) = q.user_order.iter().position(|u| u == user) else {
        return;
    };
    q.user_order.remove(idx);
    if idx < q.rr_next {
        q.rr_next -= 1;
    }
    if q.rr_next >= q.user_order.len() {
        q.rr_next = 0;
    }
}

/// `pump()`: take the jobs that may start now, counted as running.
fn pump(q: &mut Queue) -> Vec<Job> {
    let mut started = Vec::new();
    while q.global_running < q.limits.global && !q.user_order.is_empty() {
        let n = q.user_order.len();
        let mut best: Option<(usize, usize, usize)> = None;
        for k in 0..n {
            let idx = (q.rr_next + k) % n;
            let user = &q.user_order[idx];
            let Some(job) = runnable(q, user) else {
                continue;
            };
            let busy = count(&q.user_running, user);
            if best.is_none_or(|(_, _, b)| busy < b) {
                best = Some((idx, job, busy));
            }
        }
        let Some((idx, job_idx, _)) = best else {
            break;
        };
        let user = q.user_order[idx].clone();
        let Some(job) = q.user_queues.get_mut(&user).and_then(|j| j.remove(job_idx)) else {
            break;
        };
        q.rr_next = (idx + 1) % n;
        if q.user_queues.get(&user).is_none_or(VecDeque::is_empty) {
            remove_user(q, &user);
        }
        dec(&mut q.hook_pending, &job.hook_id);
        dec(&mut q.user_pending, &job.user_id);
        inc(&mut q.hook_running, &job.hook_id);
        inc(&mut q.user_running, &job.user_id);
        q.global_running += 1;
        started.push(job);
    }
    started
}

/// `start(job)`: renew the claim, run, then free the slot and pump again.
fn spawn_job(job: Job) {
    tokio::spawn(async move {
        if job.run.refresh().await {
            job.run.fire().await;
        } else {
            tracing::info!(hook_id = %job.hook_id, "Queued webhook run skipped: its delivery claim was taken over");
        }
        let mut q = queue();
        dec(&mut q.hook_running, &job.hook_id);
        dec(&mut q.user_running, &job.user_id);
        q.global_running -= 1;
        let next = pump(&mut q);
        drop(q);
        next.into_iter().for_each(spawn_job);
        IDLE.notify_waiters();
    });
}

/// A queued job's claim: job id, user, database, hook, delivery, token.
type Claimed = (u64, String, PgPool, String, Option<String>, Option<String>);

/// The claim-renewal timer, running only while something is queued: every
/// queued run's claim is renewed; a run whose claim was taken over is dropped
/// without releasing anything.
async fn refresh_loop() {
    loop {
        tokio::time::sleep(QUEUE_REFRESH_INTERVAL).await;
        let jobs: Vec<Claimed> = {
            let mut q = queue();
            if q.user_queues.values().all(VecDeque::is_empty) {
                q.refreshing = false;
                return;
            }
            q.user_queues
                .values()
                .flatten()
                .map(|j| {
                    (
                        j.id,
                        j.user_id.clone(),
                        j.run.db.clone(),
                        j.hook_id.clone(),
                        j.run.delivery.clone(),
                        j.run.claim.clone(),
                    )
                })
                .collect()
        };
        for (id, user, db, hook, delivery, claim) in jobs {
            let (Some(d), Some(t)) = (delivery, claim) else {
                continue;
            };
            if refresh_delivery(&db, &hook, &d, &t).await {
                continue;
            }
            let mut q = queue();
            let Some(list) = q.user_queues.get_mut(&user) else {
                continue;
            };
            let Some(pos) = list.iter().position(|j| j.id == id) else {
                continue; // started or dropped meanwhile
            };
            list.remove(pos);
            let empty = list.is_empty();
            dec(&mut q.hook_pending, &hook);
            dec(&mut q.user_pending, &user);
            if empty {
                remove_user(&mut q, &user);
            }
            tracing::info!(hook_id = %hook, "Queued webhook run dropped: its delivery claim was taken over");
        }
        IDLE.notify_waiters();
    }
}

/// `shutdownWebhookTasks(timeout)`: stop accepting, drop every queued run
/// and release its claim, then give the running ones until the deadline.
/// `false` when runs were still going at the deadline. For the server's
/// shutdown sequence.
pub(crate) async fn shutdown(timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let dropped: Vec<Job> = {
        let mut q = queue();
        q.accepting = false;
        let jobs: Vec<Job> = q.user_queues.drain().flat_map(|(_, j)| j).collect();
        for j in &jobs {
            dec(&mut q.hook_pending, &j.hook_id);
            dec(&mut q.user_pending, &j.user_id);
        }
        q.user_order.clear();
        q.rr_next = 0;
        jobs
    };
    if !dropped.is_empty() {
        tracing::warn!(
            count = dropped.len(),
            "Dropping queued webhook runs at shutdown"
        );
    }
    let releases = futures_util::future::join_all(dropped.iter().map(|j| j.run.release()));
    let _ = tokio::time::timeout_at(deadline, releases).await;
    loop {
        let idle = IDLE.notified();
        if queue().global_running == 0 {
            return true;
        }
        if tokio::time::timeout_at(deadline, idle).await.is_err() {
            return queue().global_running == 0;
        }
    }
}

// ── routes ───────────────────────────────────────────────────────────────

fn reply(status: StatusCode, body: &Value) -> Response {
    (status, axum::Json(body.clone())).into_response()
}

fn retry_later(error: &str) -> Response {
    let mut res = reply(StatusCode::SERVICE_UNAVAILABLE, &json!({ "error": error }));
    res.headers_mut()
        .insert(header::RETRY_AFTER, RETRY_AFTER_SECONDS.into());
    res
}

/// The request headers as `Headers.forEach` lists them: lower-case names,
/// repeated values joined with `, `.
fn header_record(headers: &HeaderMap) -> Map<String, Value> {
    let mut out: Map<String, Value> = Map::new();
    for (name, value) in headers {
        let v = String::from_utf8_lossy(value.as_bytes()).into_owned();
        match out.get_mut(name.as_str()) {
            Some(Value::String(prev)) => {
                prev.push_str(", ");
                prev.push_str(&v);
            }
            _ => {
                out.insert(name.as_str().to_owned(), Value::String(v));
            }
        }
    }
    out
}

/// The request body as the framework parsed it: JSON, a form as an object
/// (last value wins), else the text; `None` for an empty body. With
/// `github_form`, a form's `payload` field carries the JSON (`parsePayload`).
// ponytail: a body Elysia would refuse as malformed JSON is the text here;
// the receivers answer before parsing in every case a sender relies on.
fn parse_payload(raw: &[u8], content_type: Option<&str>, github_form: bool) -> Option<Value> {
    let text = String::from_utf8_lossy(raw);
    if text.is_empty() {
        return None;
    }
    if content_type.is_some_and(|t| t.contains("application/x-www-form-urlencoded")) {
        let pairs: Vec<(String, String)> = url::form_urlencoded::parse(raw).into_owned().collect();
        if github_form && let Some((_, inner)) = pairs.iter().find(|(k, _)| k == "payload") {
            return serde_json::from_str(inner)
                .ok()
                .or_else(|| Some(form(&pairs)));
        }
        return Some(form(&pairs));
    }
    Some(serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.into_owned())))
}

fn form(pairs: &[(String, String)]) -> Value {
    Value::Object(
        pairs
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect(),
    )
}

/// The hook's `webhookSecret`, when set (a non-string makes Node's crypto
/// throw: a 500).
fn secret(hook: &DueHook) -> Result<Option<&str>, Failure> {
    match hook.trigger_config.get("webhookSecret") {
        s if !truthy(s) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(Failure::internal("The \"key\" argument must be a string")),
        None => Ok(None),
    }
}

fn env(state: &AppState) -> Arc<Env> {
    Arc::new(state.env().clone())
}

/// `POST /api/webhooks/{path}`.
async fn by_path(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    headers: HeaderMap,
    raw: Bytes,
) -> Result<Response, Failure> {
    tracing::info!(webhook_path = %path, "Webhook received");
    let db = state.db()?;
    let matching = schedule_fire::webhook_hooks_by_path(db, &path).await?;
    // No hook claims this path: nothing was authenticated, fire nothing.
    if matching.is_empty() {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Webhook not found" }),
        ));
    }
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok());
    // Each hook is verified on its own secret; only those fire.
    let mut verified = Vec::new();
    let mut any_secret = false;
    for hook in matching {
        let Some(s) = secret(&hook)? else {
            tracing::warn!(webhook_path = %path, hook_id = %hook.id, "Webhook hook skipped: no webhookSecret configured");
            continue;
        };
        any_secret = true;
        if verify_hmac_sha256(&raw, s, signature) {
            verified.push(hook);
        } else {
            tracing::warn!(webhook_path = %path, hook_id = %hook.id, "Webhook signature verification failed");
        }
    }
    if verified.is_empty() {
        let error = if any_secret {
            "Invalid or missing webhook signature"
        } else {
            "Webhook secret not configured. Set a webhookSecret on this hook."
        };
        return Ok(reply(StatusCode::UNAUTHORIZED, &json!({ "error": error })));
    }
    // Queue room before the delivery id is claimed: a 503 stays new.
    let items: Vec<(&str, &str)> = verified
        .iter()
        .map(|h| (h.id.as_str(), h.user_id.as_str()))
        .collect();
    let Some(tickets) = reserve(&items) else {
        tracing::warn!(webhook_path = %path, "Webhook rejected: run queue full");
        return Ok(retry_later("Webhook run queue is full; retry later"));
    };
    let delivery = delivery_id(&headers);
    let mut to_fire = Vec::new();
    for (hook, ticket) in verified.into_iter().zip(tickets) {
        let claim = match &delivery {
            Some(d) => match claim_delivery(db, &hook.id, d).await {
                Some(t) => Some(t),
                None => continue, // the ticket's drop gives its room back
            },
            None => None,
        };
        to_fire.push((hook, ticket, claim));
    }
    if to_fire.is_empty() {
        tracing::info!(webhook_path = %path, delivery_id = ?delivery, "Duplicate webhook delivery ignored");
        return Ok(reply(
            StatusCode::OK,
            &json!({ "received": true, "duplicate": true }),
        ));
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let payload = parse_payload(&raw, content_type, true);
    let mut webhook = json!({ "path": path, "method": "POST", "headers": header_record(&headers) });
    let mut failure = json!({ "path": path, "deliveryId": delivery });
    if let Some(p) = &payload {
        webhook["body"] = p.clone();
        failure["body"] = p.clone();
    }
    let ctx = json!({ "webhook": webhook });
    let failure_ctx = json!({ "webhook": failure });
    let env = env(&state);
    let mut queued = 0;
    for (hook, ticket, claim) in to_fire {
        let run = WebhookRun {
            db: db.clone(),
            env: env.clone(),
            hook,
            target: None,
            ctx: ctx.clone(),
            delivery: delivery.clone(),
            claim,
            failure_ctx: failure_ctx.clone(),
        };
        if ticket.submit(run) {
            queued += 1;
        }
    }
    if queued == 0 {
        tracing::warn!(webhook_path = %path, "Webhook rejected: shutting down");
        return Ok(retry_later("Server is shutting down; retry later"));
    }
    Ok(reply(
        StatusCode::ACCEPTED,
        &json!({ "received": true, "accepted": true, "hooks": queued }),
    ))
}

/// `renderTemplate(template, data)`: `{{a.b}}` from `data`, empty when absent.
fn render_template(template: &str, data: &Value) -> String {
    static VAR: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\{\{([^}]+)\}\}").unwrap_or_else(|e| panic!("{e}")));
    VAR.replace_all(template, |c: &regex::Captures<'_>| {
        let mut value = data;
        for key in octipus_models::js::trim(&c[1]).split('.') {
            let next = match value {
                Value::Object(m) => m.get(key),
                Value::Array(a) => key.parse::<usize>().ok().and_then(|i| a.get(i)),
                _ => None,
            };
            match next {
                Some(v) => value = v,
                None => return String::new(),
            }
        }
        match value {
            Value::Null => String::new(),
            v => super::js_string(v),
        }
    })
    .into_owned()
}

/// `{ ...v }`: an object's entries, an array's or string's indexes.
fn spread(v: Option<&Value>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .enumerate()
            .map(|(i, x)| (i.to_string(), x.clone()))
            .collect(),
        Some(Value::String(s)) => s
            .encode_utf16()
            .enumerate()
            .map(|(i, u)| (i.to_string(), Value::String(String::from_utf16_lossy(&[u]))))
            .collect(),
        _ => Map::new(),
    }
}

/// The trigger context of an incoming delivery and the context a failure
/// row stores: the payload, with `messageTemplate` rendered into
/// `_renderedMessage`.
fn incoming_context(
    hook: &DueHook,
    hook_id: &str,
    headers: &HeaderMap,
    raw: &[u8],
    delivery: Option<&str>,
) -> Result<(Value, Value), Failure> {
    let req_headers = Value::Object(header_record(headers));
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let payload = parse_payload(raw, content_type, false);
    let rendered = match hook.trigger_config.get("messageTemplate") {
        t if !truthy(t) => None,
        Some(Value::String(t)) => {
            let mut data = json!({ "headers": req_headers });
            if let Some(p) = &payload {
                data["body"] = p.clone();
            }
            Some(render_template(t, &data))
        }
        Some(_) => {
            return Err(Failure::internal(
                "triggerConfig.messageTemplate.replace is not a function",
            ));
        }
        None => None,
    };
    let body = match &rendered {
        // An empty render is falsy: the payload goes as it came.
        Some(r) if !r.is_empty() => {
            let mut b = spread(payload.as_ref());
            b.insert("_renderedMessage".into(), Value::String(r.clone()));
            Some(Value::Object(b))
        }
        _ => payload.clone(),
    };
    let path = hook
        .trigger_config
        .get("webhookPath")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String(hook_id.to_owned()));
    let mut webhook = json!({ "path": path, "method": "POST", "headers": req_headers });
    if let Some(b) = body {
        webhook["body"] = b;
    }
    let mut failure = json!({ "hookId": hook_id, "deliveryId": delivery });
    if let Some(p) = &payload {
        failure["body"] = p.clone();
    }
    Ok((json!({ "webhook": webhook }), json!({ "webhook": failure })))
}

/// `POST /api/hooks/incoming/{hookId}`.
async fn incoming(
    State(state): State<Arc<AppState>>,
    Path(hook_id): Path<String>,
    headers: HeaderMap,
    raw: Bytes,
) -> Result<Response, Failure> {
    let db = state.db()?;
    // Drizzle sends the id as a uuid parameter: anything else is a query error.
    if !is_uuid(&hook_id) {
        return Err(Failure::internal(format!(
            "invalid input syntax for type uuid: \"{hook_id}\""
        )));
    }
    let Some((hook, trigger)) = schedule_fire::enabled_hook(db, &hook_id).await? else {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Webhook not found or disabled" }),
        ));
    };
    if trigger != "webhook" {
        return Ok(reply(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Hook is not a webhook trigger" }),
        ));
    }
    let Some(s) = secret(&hook)? else {
        tracing::warn!(%hook_id, "Incoming webhook rejected: no webhookSecret configured");
        return Ok(reply(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "Webhook secret not configured. Set a webhookSecret in the hook triggerConfig." }),
        ));
    };
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let bearer = text("authorization").and_then(|a| a.strip_prefix("Bearer "));
    let given = text("x-webhook-secret");
    // Both compared, so timing does not tell which header was tried.
    let bearer_ok = bearer.is_some_and(|b| secure_compare(b, s));
    let header_ok = given.is_some_and(|g| secure_compare(g, s));
    if !bearer_ok && !header_ok {
        tracing::warn!(%hook_id, "Incoming webhook auth failed");
        return Ok(reply(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "Invalid webhook secret" }),
        ));
    }
    tracing::info!(%hook_id, hook_name = %hook.name, "Incoming webhook received");
    let Some(ticket) =
        reserve(&[(hook.id.as_str(), hook.user_id.as_str())]).and_then(|mut t| t.pop())
    else {
        tracing::warn!(%hook_id, "Incoming webhook rejected: run queue full");
        return Ok(retry_later("Webhook run queue is full; retry later"));
    };
    let delivery = delivery_id(&headers);
    let claim = match &delivery {
        Some(d) => {
            let Some(t) = claim_delivery(db, &hook.id, d).await else {
                drop(ticket);
                tracing::info!(%hook_id, delivery_id = ?delivery, "Duplicate incoming webhook delivery ignored");
                return Ok(reply(
                    StatusCode::OK,
                    &json!({ "status": "duplicate", "duplicate": true, "hookId": hook.id, "hookName": hook.name }),
                ));
            };
            Some(t)
        }
        None => None,
    };
    let (ctx, failure_ctx) =
        incoming_context(&hook, &hook_id, &headers, &raw, delivery.as_deref())?;
    let hook_name = hook.name.clone();
    let id = hook.id.clone();
    let run = WebhookRun {
        db: db.clone(),
        env: env(&state),
        hook,
        target: Some(hook_id.clone()),
        ctx,
        delivery: delivery.clone(),
        claim,
        failure_ctx,
    };
    if !ticket.submit(run) {
        tracing::warn!(%hook_id, delivery_id = ?delivery, "Incoming webhook rejected: shutting down");
        return Ok(retry_later("Server is shutting down; retry later"));
    }
    Ok(reply(
        StatusCode::ACCEPTED,
        &json!({ "status": "accepted", "accepted": true, "hookId": id, "hookName": hook_name, "hooks": 1 }),
    ))
}

/// The `webhooks` group (both routes are public).
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |path| NativeRoute {
        method: "POST",
        path,
        group: Some("webhooks"),
    };
    vec![
        (route("/api/webhooks/{path}"), post(by_path)),
        (route("/api/hooks/incoming/{hookId}"), post(incoming)),
    ]
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    /// A relay replay's mark (and the sender address it vouched for) is gone
    /// before a hook records the request headers.
    #[test]
    fn hook_records_never_hold_the_relay_replay_mark() {
        let mut replayed = HeaderMap::new();
        crate::hosted_relay::mark_replay_for_test(&mut replayed, "203.0.113.7");
        replayed.insert("x-hub-signature-256", HeaderValue::from_static("sha256=ab"));
        crate::hosted_relay::strip_replay(&mut replayed);
        let record = header_record(&replayed);
        assert!(!record.contains_key("x-octipus-relay"));
        assert!(!record.contains_key("x-forwarded-for"));
        assert!(record.contains_key("x-hub-signature-256"));
    }

    fn sign(body: &[u8], secret: &str) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap_or_else(|e| panic!("{e}"));
        mac.update(body);
        format!(
            "sha256={}",
            mac.finalize()
                .into_bytes()
                .iter()
                .fold(String::new(), |mut s, b| {
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{b:02x}"));
                    s
                })
        )
    }

    #[test]
    fn signatures_are_checked_over_the_raw_bytes() {
        let body = br#"{"a": 1}"#;
        let good = sign(body, "s3cret");
        assert!(verify_hmac_sha256(body, "s3cret", Some(&good)));
        assert!(verify_hmac_sha256(
            body,
            "s3cret",
            Some(&format!(" SHA256 = {} ", &good[7..]))
        ));
        assert!(!verify_hmac_sha256(br#"{"a":1}"#, "s3cret", Some(&good)));
        assert!(!verify_hmac_sha256(body, "other", Some(&good)));
        assert!(!verify_hmac_sha256(body, "s3cret", None));
        assert!(!verify_hmac_sha256(body, "s3cret", Some(&good[7..])));
        assert!(!verify_hmac_sha256(
            body,
            "s3cret",
            Some(&format!("sha1={}", &good[7..]))
        ));
        assert!(!verify_hmac_sha256(
            body,
            "s3cret",
            Some(&good[..good.len() - 1])
        ));
    }

    #[test]
    fn delivery_ids_take_the_most_specific_header() {
        let mut h = HeaderMap::new();
        assert_eq!(delivery_id(&h), None);
        h.insert("idempotency-key", HeaderValue::from_static(" k1 "));
        assert_eq!(delivery_id(&h).as_deref(), Some("k1"));
        h.insert("x-github-delivery", HeaderValue::from_static("  "));
        assert_eq!(delivery_id(&h).as_deref(), Some("k1"));
        h.insert("svix-id", HeaderValue::from_static("sv"));
        assert_eq!(delivery_id(&h).as_deref(), Some("sv"));
        assert_ne!(dedupe_key("h", "a"), dedupe_key("h2", "a"));
    }

    #[test]
    fn payloads_and_templates_follow_node() {
        let form = Some("application/x-www-form-urlencoded");
        assert_eq!(
            parse_payload(b"payload=%7B%22a%22%3A1%7D", form, true),
            Some(json!({ "a": 1 }))
        );
        assert_eq!(
            parse_payload(b"payload=%7B%22a%22%3A1%7D", form, false),
            Some(json!({ "payload": "{\"a\":1}" }))
        );
        assert_eq!(
            parse_payload(b"x=1&x=2", form, true),
            Some(json!({ "x": "2" }))
        );
        assert_eq!(parse_payload(b"", None, true), None);
        assert_eq!(
            parse_payload(b"nope", Some("text/plain"), true),
            Some(json!("nope"))
        );
        let data = json!({ "body": { "a": { "b": [10, null] }, "n": 0 }, "headers": { "x": "y" } });
        assert_eq!(
            render_template(
                "{{ body.a.b.0 }}-{{body.a.b.1}}-{{body.n}}-{{headers.x}}-{{nope.x}}",
                &data
            ),
            "10--0-y-"
        );
    }

    #[tokio::test]
    async fn queue_bounds_refuse_all_or_nothing() {
        let held =
            reserve(&vec![("qb-hook", "qb-user"); 50]).unwrap_or_else(|| panic!("room for 50"));
        assert!(reserve(&[("qb-hook", "qb-user")]).is_none(), "hook bound");
        assert!(
            reserve(&[("qb-other", "qb-user"), ("qb-hook", "qb-user")]).is_none(),
            "all or nothing"
        );
        drop(held);
        let again = reserve(&[("qb-hook", "qb-user")]);
        assert!(again.is_some(), "dropped tickets give their room back");
        drop(again);
        assert_eq!(count(&queue().hook_pending, "qb-hook"), 0);
    }
}
