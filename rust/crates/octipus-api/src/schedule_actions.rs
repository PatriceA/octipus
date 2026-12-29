//! The hook actions of `executeAction` (src/hooks/actions.ts) that need the
//! install, for [`crate::schedule_fire`]: the module gate, `executeNotify`,
//! `executeSpawnAgent` (orchestrated root turn or direct spawn) and
//! `executeTool`.
//!
//! The cron tick fires with a pool and an environment only, so the install
//! (agent host, gateway, settings) comes from the state [`bind`] registers.
//! The hook being run, the trigger type, and whether the run never started
//! (`notStarted`) or was dropped by a user's `/stop` (`droppedByStop`) travel
//! in a task-local around the action ([`scoped`]).
//!
//! A hook's `projectPath` becomes the project of the session it runs in
//! ([`crate::project_folder::assign`]). Not ported: inline-UI fallback text. A
//! `readOnly` turn runs under `octipus_tools::read_only_turn`. A direct spawn runs outside the session's turn queue.

use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::future::BoxFuture;
use octipus_agent::service::MessageOptions;
use octipus_core::config::Env;
use octipus_models::js;
use octipus_models::registry::ModelRegistry;
use octipus_models::resolve::{Requester, resolve_by_name, resolve_by_topic};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::AppState;
use crate::cron::{DueHook, truthy};
use crate::project_folder::NotAssigned;
use crate::routes::channels::delivery::{self, EXTERNAL, Reason};
use crate::routes::channels::registry::{self, Outbound};
use crate::schedule_fire::{ActionResult, interpolate, js_str};
use crate::schedule_guard::{self, Closing};

static STATE: RwLock<Weak<AppState>> = RwLock::new(Weak::new());

/// Register the install whose agent host, gateway and settings scheduled
/// actions use. Call once the router built the state.
// ponytail: one install per process, like `note_embed::bind`.
pub fn bind(state: &Arc<AppState>) {
    *STATE.write().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(state);
}

pub(crate) fn state() -> Option<Arc<AppState>> {
    STATE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

/// `ActionResult.notStarted` / `droppedByStop`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Halt {
    #[default]
    Ran,
    NotStarted,
    DroppedByStop,
}

/// The runs under way in this process: the schedule of each, and what to
/// cancel when it has to stop.
type Runs = HashMap<uuid::Uuid, (String, Vec<CancellationToken>)>;
static RUNS: LazyLock<Mutex<Runs>> = LazyLock::new(Mutex::default);

fn runs() -> MutexGuard<'static, Runs> {
    RUNS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A run in [`RUNS`], until it ends however it does.
struct UnderWay(uuid::Uuid);

impl Drop for UnderWay {
    fn drop(&mut self) {
        runs().remove(&self.0);
    }
}

/// Which schedules run in this process, once for each run. An agent can work
/// on after the run that started it; its `origin` names the schedule.
pub(crate) fn under_way() -> Vec<String> {
    runs().values().map(|(hook, _)| hook.clone()).collect()
}

/// Ask the runs of these schedules to stop: one that waits for its chat does
/// not start any more.
pub(crate) fn stop_runs(hooks: &[String]) {
    for (hook, tokens) in runs().values() {
        if hooks.contains(hook) {
            for token in tokens {
                token.cancel();
            }
        }
    }
}

/// Cancel `token` too when the current run has to stop.
pub(crate) fn stops(token: &CancellationToken) {
    let _ = RUN.try_with(|r| {
        if r.stop.is_cancelled() {
            token.cancel();
        }
        if let Some((_, tokens)) = runs().get_mut(&r.id.0) {
            tokens.push(token.clone());
        }
    });
}

/// The origin of an agent started now: the schedule it works for, if any.
pub(crate) fn origin() -> octipus_agent::persistence::AmbientOrigin {
    octipus_agent::persistence::AmbientOrigin {
        hook_id: current().map(|(hook, _)| hook.id),
        ..Default::default()
    }
}

struct Run {
    id: UnderWay,
    stop: CancellationToken,
    hook: DueHook,
    trigger: String,
    halt: Cell<Halt>,
}

tokio::task_local! {
    static RUN: Run;
}

/// Whether the schedule may run: not one that is gone, or whose workspace is
/// being deleted.
async fn there(db: &PgPool, hook: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM hooks WHERE id = $1::uuid AND {})",
        crate::cron::NOT_DELETING
    )))
    .bind(hook)
    .fetch_one(db)
    .await
}

/// Run `action` for `hook` (fired as `trigger`) with the run's task-local.
/// Everything a schedule does goes through here, also a run its owner asks
/// for and the commands that decide whether it runs.
pub(crate) async fn scoped<F: Future<Output = ActionResult>>(
    db: &PgPool,
    hook: &DueHook,
    trigger: &str,
    action: F,
) -> (ActionResult, Halt) {
    let (id, stop) = (uuid::Uuid::new_v4(), CancellationToken::new());
    runs().insert(id, (hook.id.clone(), vec![stop.clone()]));
    let run = Run {
        id: UnderWay(id),
        stop,
        hook: hook.clone(),
        trigger: trigger.to_owned(),
        halt: Cell::new(Halt::Ran),
    };
    // After it is in `RUNS`: a deletion that began earlier is seen here, and
    // one that begins later finds the run there and stops it.
    match there(db, &hook.id).await {
        Ok(true) => {}
        Ok(false) => {
            let why = "The schedule or its workspace was deleted before its run started";
            return (failed(why), Halt::NotStarted);
        }
        Err(e) => return (failed(e.to_string()), Halt::NotStarted),
    }
    RUN.scope(run, async {
        let r = action.await;
        (r, RUN.with(|r| r.halt.get()))
    })
    .await
}

/// The hook and trigger type of the run, when [`scoped`] set them.
pub(crate) fn current() -> Option<(DueHook, String)> {
    RUN.try_with(|r| (r.hook.clone(), r.trigger.clone())).ok()
}

fn halt(h: Halt) {
    let _ = RUN.try_with(|r| r.halt.set(h));
}

pub(crate) fn failed(error: impl Into<String>) -> ActionResult {
    ActionResult {
        success: false,
        data: None,
        error: Some(error.into()),
    }
}

/// `interpolateTemplate(config[key] || fallback, context)`: a truthy value
/// that is no string throws in `template.replace`.
fn template(
    config: &Value,
    key: &str,
    fallback: &str,
    ctx: &Value,
    now: DateTime<Utc>,
) -> Result<String, ActionResult> {
    match config.get(key) {
        Some(Value::String(t)) if !t.is_empty() => Ok(interpolate(t, ctx, now)),
        Some(v) if truthy(Some(v)) => Err(failed("template.replace is not a function")),
        _ => Ok(interpolate(fallback, ctx, now)),
    }
}

/// The module gate of `executeAction`: an automation of a module that is
/// off does not run.
pub(crate) async fn module_off(db: &PgPool, env: &Env, config: &Value) -> Option<ActionResult> {
    let id = config.get("module")?.as_str()?;
    let m = crate::routes::modules::module_by_id(id)?;
    let state = state();
    let on = if let Some(n) = state.as_ref().and_then(|s| s.native.as_ref()) {
        crate::routes::tool_registry::enabled_modules(n).await
    } else {
        // ponytail: unbound (a test pool): settings only, read per run.
        let n = crate::pipeline::Native::new(db.clone(), env.clone());
        crate::routes::tool_registry::enabled_modules(&n).await
    };
    (!on.contains(m.id.as_str())).then(|| {
        failed(format!(
            "The {} module is switched off on this install, so this automation does not run.",
            m.title
        ))
    })
}

// ── notify ──────────────────────────────────────────────────────────────

const STOPPED: &str = "The schedule was stopped";
const NOT_ALLOWED: &str = "not linked to you and not an approved shared destination; ask an admin to add it under Admin → Notification destinations";
/// `IN_APP_CHANNELS`.
const IN_APP: [&str; 2] = ["webchat", "api"];
/// `RETRY_DELAYS_MS[0]`.
const FIRST_RETRY_MS: i64 = 30_000;

/// `parseChannelTarget(spec)`.
fn parse_channel_target(spec: &str) -> Option<(String, String)> {
    let idx = spec.find(':').filter(|i| *i > 0)?;
    let kind = js::trim(&spec[..idx]);
    let id = js::trim(&spec[idx + 1..]);
    (!kind.is_empty() && !id.is_empty()).then(|| (kind.to_owned(), id.to_owned()))
}

/// `explicitNotifyTargets(config)`.
fn explicit_targets(c: &Value) -> Vec<(String, String)> {
    let mut out: Vec<_> = c
        .get("notifyChannels")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| parse_channel_target(&js_str(s)))
                .collect()
        })
        .unwrap_or_default();
    if let (Some(t), Some(i)) = (c.get("channelType"), c.get("channelId"))
        && truthy(Some(t))
        && truthy(Some(i))
    {
        out.push((js_str(t), js_str(i)));
    }
    out
}

/// `ownerTargets(loadNotifyScope(user))`: `(type, id, label)`.
// ponytail: verified `channel_identities` only, as `delivery::allowed`
// decides ownership; legacy JSON bindings join when that check reads them.
async fn owner_targets(
    db: &PgPool,
    user: &str,
) -> Result<Vec<(String, String, String)>, sqlx::Error> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT channel_type, external_id, external_handle FROM channel_identities
          WHERE user_id = $1::uuid AND verified_at IS NOT NULL AND channel_type = ANY($2)
          ORDER BY created_at, id",
    )
    .bind(user)
    .bind(EXTERNAL.map(str::to_owned).to_vec())
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(t, id, handle)| {
            let label = format!(
                "{t}:{}",
                handle
                    .filter(|h| !h.is_empty())
                    .unwrap_or_else(|| id.clone())
            );
            (t, id, label)
        })
        .collect())
}

/// `DurableDeliveryResult`.
#[derive(Debug, PartialEq, Eq)]
enum Sent {
    Ok,
    Queued(String),
    NotAllowed(String),
    Failed(String),
}

/// `webChatChannel.sendToUser`: only a connection showing the chat page.
fn send_in_app(user: &str, content: &str) -> Result<(), String> {
    let no_page = || format!("No open chat page for user: {user}");
    let state = state().ok_or_else(no_page)?;
    let gw = state
        .gateway()
        .filter(|gw| {
            gw.connections_by_user(user)
                .iter()
                .any(|c| c.resources.contains("chat:inbox"))
        })
        .ok_or_else(no_page)?;
    gw.hub().publish_event(octipus_agent::hub::NewEvent::new(
        "chat.message",
        "webchat",
        Some(user),
        None,
        json!({
            "role": "assistant",
            "content": content,
            "proactive": true,
            "messageId": uuid::Uuid::new_v4().to_string(),
            "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        }),
    ));
    Ok(())
}

/// `deliverDurably(user, type, id, {content}, {kind, meta})`.
async fn deliver_durably(
    db: &PgPool,
    user: &str,
    kind: &str,
    id: &str,
    content: &str,
    job: &str,
    meta: &Value,
) -> Sent {
    if IN_APP.contains(&kind) {
        if id != user {
            return Sent::NotAllowed(format!("{kind}:{id} is {NOT_ALLOWED}"));
        }
        return send_in_app(user, content).map_or_else(Sent::Failed, |()| Sent::Ok);
    }
    let msg = Outbound::text(content);
    let sent = match meta["session"].as_str() {
        Some(session) => delivery::deliver_from(db, user, kind, id, &msg, session).await,
        None => delivery::deliver(db, user, kind, id, &msg).await,
    };
    let error = match sent {
        Ok(_) => return Sent::Ok,
        Err((Reason::NotAllowed, e)) => return Sent::NotAllowed(e),
        Err((Reason::Unresolved, e)) => return Sent::Failed(e),
        Err((Reason::SendFailed, e)) => e,
    };
    if registry::get(kind).is_none() {
        // `UnifiedMessagingInterface.send`'s wording.
        return Sent::Failed(format!("Channel not registered: {kind}"));
    }
    if !EXTERNAL.contains(&kind) {
        return Sent::Failed(error);
    }
    let queued = sqlx::query(
        "INSERT INTO channel_deliveries (user_id, channel_type, channel_id, content, thread_id, kind, meta,
           attempts, last_error, next_attempt_at)
         VALUES ($1::uuid, $2, $3, $4, NULL, $5, $6::jsonb, 1, $7, now() + $8::bigint * interval '1 millisecond')",
    )
    .bind(user)
    .bind(kind)
    .bind(id)
    .bind(content)
    .bind(job)
    .bind(meta.to_string())
    .bind(&error)
    .bind(FIRST_RETRY_MS)
    .execute(db)
    .await;
    match queued {
        Ok(_) => {
            tracing::warn!(user, kind, job, error = %error, "Channel send failed; queued for retry");
            Sent::Queued(error)
        }
        Err(err) => {
            tracing::error!(%err, user, kind, "Channel send failed and could not be queued for retry");
            Sent::Failed(error)
        }
    }
}

/// `executeNotify`.
pub(crate) async fn notify(
    db: &PgPool,
    hook: Option<&DueHook>,
    config: &Value,
    ctx: &Value,
    now: DateTime<Utc>,
) -> ActionResult {
    // An incoming webhook's rendered template stands in for a missing
    // `notifyMessage`.
    let rendered = ctx
        .pointer("/webhook/body/_renderedMessage")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty() && !truthy(config.get("notifyMessage")));
    let message = match rendered {
        Some(m) => interpolate(m, ctx, now),
        None => match template(config, "notifyMessage", "Hook triggered", ctx, now) {
            Ok(m) => m,
            Err(r) => return r,
        },
    };
    let Some(hook) = hook else {
        return failed("Notify hook has no owner");
    };
    let mut targets: Vec<(String, String, String)> = Vec::new();
    if truthy(config.get("notifyOwner")) {
        let own = match owner_targets(db, &hook.user_id).await {
            Ok(o) => o,
            Err(e) => return failed(e.to_string()),
        };
        if own.is_empty() {
            return failed(
                "No channels linked to your account. Link a channel in Settings → Channels.",
            );
        }
        targets.extend(own);
    }
    for (t, id) in explicit_targets(config) {
        let label = format!("{t}:{id}");
        targets.push((t, id, label));
    }
    if targets.is_empty() {
        return failed(
            "No notification channels configured. Enable \"Notify me\" or add explicit channels.",
        );
    }
    let meta = json!({ "hookId": hook.id });
    let (mut results, mut skipped, mut skip_errors) = (Vec::new(), Vec::new(), Vec::new());
    for (kind, id, label) in targets {
        match deliver_durably(db, &hook.user_id, &kind, &id, &message, "hook_notify", &meta).await {
            Sent::Ok => results.push(json!({ "channel": label, "success": true })),
            Sent::Queued(e) => results.push(json!({ "channel": label, "success": false, "queued": true, "error": format!("{e} (queued for retry)") })),
            Sent::NotAllowed(e) => {
                tracing::warn!(hook_id = %hook.id, user_id = %hook.user_id, channel_type = %kind, channel_id = %id,
                    "Notify hook target is not linked to the hook owner nor an approved shared destination; skipping it");
                skipped.push(label);
                skip_errors.push(e);
            }
            Sent::Failed(e) => results.push(json!({ "channel": label, "success": false, "error": e })),
        }
    }
    let ok = |r: &Value| r["success"] == true || r["queued"] == true;
    let any_success = results.iter().any(ok);
    if !any_success && results.is_empty() {
        return ActionResult {
            success: false,
            data: Some(json!({ "skipped": skipped })),
            error: Some(skip_errors.join("; ")),
        };
    }
    let summary: Vec<String> = results
        .iter()
        .filter(|r| r["success"] != true)
        .map(|r| format!("{}: {}", js_str(&r["channel"]), js_str(&r["error"])))
        .chain(skip_errors)
        .collect();
    let summary = summary.join("; ");
    let data = if skipped.is_empty() {
        json!({ "results": results })
    } else {
        json!({ "results": results, "skipped": skipped })
    };
    ActionResult {
        success: any_success,
        data: Some(data),
        error: (!any_success).then(|| {
            if summary.is_empty() {
                "All notification channels failed".to_owned()
            } else {
                summary
            }
        }),
    }
}

/// The hook's last run already failed, so its owner knows.
async fn failing(db: &PgPool, hook: &str) -> bool {
    sqlx::query_scalar(
        "SELECT last_error IS NOT NULL AND last_error NOT LIKE $2 FROM hooks WHERE id = $1::uuid",
    )
    .bind(hook)
    .bind(format!("{}%", crate::schedule_fire::NOT_STARTED_PREFIX))
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .unwrap_or(false)
}

/// `notifyOwnerWithResult`, not awaited by its caller.
// ponytail: no inline-UI fallback text (comes with the inline-ui item).
async fn notify_owner_with_result(db: PgPool, user: String, session: String, result: String) {
    // Which session a reply to the message carries on.
    let meta = json!({ "session": session });
    let targets = match owner_targets(&db, &user).await {
        Ok(t) => t,
        Err(err) => return tracing::error!(%err, "Failed to notify owner with orchestrated result"),
    };
    let text = if js::utf16_len(&result) > 3000 {
        format!(
            "{}\n\n…(truncated)",
            &result[..js::utf16_to_byte(&result, 3000)]
        )
    } else {
        result
    };
    for (kind, id, _) in targets {
        match deliver_durably(&db, &user, &kind, &id, &text, "hook_result", &meta).await {
            Sent::Ok | Sent::Queued(_) => {}
            Sent::NotAllowed(e) | Sent::Failed(e) => {
                tracing::warn!(error = %e, channel = %kind, "Failed to notify owner channel");
            }
        }
    }
}

// ── sessions ────────────────────────────────────────────────────────────

/// `resolveSession(id, user, 'hook')` for a fresh uuid: a `hook` session in
/// the user's default workspace, named after the routine so it can be found
/// and answered there.
///
/// # Errors
/// The database error, or `RowNotFound` when the hook was deleted meanwhile,
/// alone or with its workspace: it must not go on in another one.
async fn create_hook_session(db: &PgPool, id: &str, hook: &DueHook) -> Result<(), sqlx::Error> {
    let lives: Option<i32> = sqlx::query_scalar(
        "WITH h AS (
           SELECT 1 FROM hooks h LEFT JOIN workspaces w ON w.id = h.workspace_id
            WHERE h.id = $4::uuid AND w.kind IS DISTINCT FROM 'deleting' FOR KEY SHARE OF h),
         made AS (
           INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, status)
           SELECT $1::uuid, $2::uuid,
                  (SELECT id FROM workspaces WHERE user_id = $2::uuid AND is_default = true LIMIT 1),
                  'hook', $1, left('Routine: ' || $3, 200), 'active' FROM h
           ON CONFLICT (id) DO NOTHING)
         SELECT 1 FROM h",
    )
    .bind(id)
    .bind(&hook.user_id)
    .bind(&hook.name)
    .bind(&hook.id)
    .fetch_optional(db)
    .await?;
    lives.map(drop).ok_or(sqlx::Error::RowNotFound)
}

/// Whether `session` is a personal session `user` owns (`canActInSession`
/// for a non-room session).
async fn owns(db: &PgPool, session: &str, user: &str) -> Result<bool, sqlx::Error> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT user_id::text, kind FROM sessions WHERE id = $1::uuid")
            .bind(session)
            .fetch_optional(db)
            .await?;
    Ok(row.is_none_or(|(owner, kind)| owner == user && kind != "room"))
}

async fn stored_session(db: &PgPool, hook: &str) -> Result<Option<Option<String>>, sqlx::Error> {
    sqlx::query_scalar("SELECT session_id::text FROM hooks WHERE id = $1::uuid")
        .bind(hook)
        .fetch_optional(db)
        .await
}

/// `resolveOwnedHookSessionId` + `persistHookSessionId` for a scheduled
/// run: the hook's own session when the owner holds it; else, with none
/// stored, a minted session saved on the hook (a concurrent first run's
/// wins); a foreign stored one gives a fresh session the hook does not keep.
/// `None`: the hook was deleted.
async fn hook_session(db: &PgPool, hook: &DueHook) -> Result<Option<String>, sqlx::Error> {
    let Some(stored) = stored_session(db, &hook.id).await? else {
        return Ok(None);
    };
    if let Some(id) = stored {
        if owns(db, &id, &hook.user_id).await? {
            return Ok(Some(id));
        }
        tracing::warn!(hook_id = %hook.id, user_id = %hook.user_id, session_id = %id,
            "Hook trigger named a session owned by another user; using the hook session instead");
        let minted = uuid::Uuid::new_v4().to_string();
        create_hook_session(db, &minted, hook).await?;
        return Ok(Some(minted));
    }
    let minted = uuid::Uuid::new_v4().to_string();
    create_hook_session(db, &minted, hook).await?;
    let saved: Option<i32> = sqlx::query_scalar(
        "UPDATE hooks SET session_id = $2::uuid WHERE id = $1::uuid AND session_id IS NULL RETURNING 1",
    )
    .bind(&hook.id)
    .bind(&minted)
    .fetch_optional(db)
    .await?;
    if saved.is_some() {
        return Ok(Some(minted));
    }
    if let Err(err) = sqlx::query("DELETE FROM sessions WHERE id = $1::uuid")
        .bind(&minted)
        .execute(db)
        .await
    {
        tracing::warn!(%err, hook_id = %hook.id, "Could not drop the session of a lost hook session mint");
    }
    Ok(stored_session(db, &hook.id).await?.flatten())
}

/// `resolveAgentScope`: the session's workspace, else the user's default.
///
/// # Errors
/// The database error, or `RowNotFound` for a session that was deleted
/// meanwhile, alone or with its workspace: its work must not go on elsewhere.
async fn workspace(
    db: &PgPool,
    session: Option<&str>,
    user: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce(s.workspace_id,
                         (SELECT id FROM workspaces WHERE user_id = $2::uuid AND is_default = true LIMIT 1))::text
           FROM (SELECT 1) one LEFT JOIN sessions s ON s.id = $1::uuid
          WHERE $1::uuid IS NULL OR (s.id IS NOT NULL AND NOT EXISTS
                (SELECT 1 FROM workspaces w WHERE w.id = s.workspace_id AND w.kind = 'deleting'))",
    )
    .bind(session)
    .bind(user)
    .fetch_one(db)
    .await
}

// ── spawn_agent ─────────────────────────────────────────────────────────

/// JavaScript `Number(v)`.
fn js_number(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js::string_to_number(s).unwrap_or(f64::NAN),
        None | Some(_) => f64::NAN,
    }
}

/// `renderAwayDigest(collectAwayDigest(backgroundUserPrincipal(user), since))`
/// through the digest route; `None` when it cannot be built (fail-soft).
async fn away_digest(
    state: &Arc<AppState>,
    user: &str,
    hours: f64,
    now: DateTime<Utc>,
) -> Option<String> {
    #[allow(clippy::cast_possible_truncation)]
    let since = now - chrono::Duration::milliseconds((hours * 3_600_000.0) as i64);
    let principal = crate::pipeline::Principal {
        user: Some(crate::pipeline::User {
            id: user.to_owned(),
            username: user.to_owned(),
            is_admin: false,
            scopes: Vec::new(),
            credential: crate::pipeline::Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: None,
    };
    let query = format!(
        "since={}",
        since.to_rfc3339_opts(SecondsFormat::Millis, true)
    );
    match crate::routes::digest::away(
        axum::extract::State(Arc::clone(state)),
        axum::Extension(principal),
        axum::extract::RawQuery(Some(query)),
    )
    .await
    {
        Ok(reply) => reply
            .body()
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned),
        Err(err) => {
            tracing::warn!(
                ?err,
                "away digest unavailable for this hook run; proceeding without it"
            );
            None
        }
    }
}

/// `resolveThreadSession`'s answer: the thread's session, or why the event
/// has none (it runs in the hook's own session).
struct Thread {
    key: Option<String>,
    session: Option<String>,
    created: bool,
    reason: Option<String>,
}

impl Thread {
    /// `threadData`.
    fn data(&self) -> Value {
        match &self.key {
            None => json!({ "key": null, "reason": self.reason }),
            // ponytail: `threadEndActions` close a thread on a webhook
            // payload action; a schedule context carries none, so `ended`
            // is always false here.
            Some(k) => {
                json!({ "key": k, "sessionId": self.session, "created": self.created, "ended": false })
            }
        }
    }
}

/// `renderThreadKey` + `checkThreadKey` + `threadSession`: one session per
/// rendered `threadKey`; a key that does not render runs in the hook's own
/// session.
async fn resolve_thread(
    db: &PgPool,
    config: &Value,
    ctx: &Value,
    hook: &DueHook,
) -> Result<Option<Thread>, String> {
    const MAX_KEY: usize = 300;
    let Some(template) = config
        .get("threadKey")
        .and_then(Value::as_str)
        .map(js::trim)
        .filter(|t| !t.is_empty())
    else {
        return Ok(None);
    };
    let re = regex::Regex::new(r"\{\{([^}]+)\}\}").map_err(|e| e.to_string())?;
    let rendered = re.replace_all(template, |c: &regex::Captures| {
        let found = c[1].trim().split('.').try_fold(ctx, |v, p| v.get(p));
        match found {
            Some(Value::String(s)) => s.clone(),
            Some(v @ (Value::Number(_) | Value::Bool(_))) => v.to_string(),
            _ => c[0].to_owned(),
        }
    });
    let key = js::trim(&rendered);
    let none = |reason: String| {
        tracing::info!(hook_id = %hook.id, %reason, "Hook event has no thread; running in the hook session");
        Ok(Some(Thread {
            key: None,
            session: None,
            created: false,
            reason: Some(reason),
        }))
    };
    if key.is_empty() {
        return none("the thread key rendered empty".into());
    }
    if let Some(m) = re.captures(key) {
        return none(format!("the event has no {}", m[1].trim()));
    }
    if key.chars().count() > MAX_KEY {
        return none(format!(
            "the thread key is longer than {MAX_KEY} characters"
        ));
    }
    let e = |e: sqlx::Error| e.to_string();
    // An idle thread (30 days) is forgotten: its next event starts anew.
    sqlx::query("DELETE FROM hook_thread_sessions WHERE hook_id = $1::uuid AND thread_key = $2 AND last_used_at < now() - interval '30 days'")
        .bind(&hook.id).bind(key).execute(db).await.map_err(e)?;
    let candidate = uuid::Uuid::new_v4().to_string();
    let inserted: Option<String> = sqlx::query_scalar(
        "INSERT INTO hook_thread_sessions (hook_id, thread_key, session_id) VALUES ($1::uuid, $2, $3::uuid)
         ON CONFLICT DO NOTHING RETURNING session_id::text",
    )
    .bind(&hook.id).bind(key).bind(&candidate).fetch_optional(db).await.map_err(e)?;
    let (session, created) = if let Some(s) = inserted {
        sqlx::query("DELETE FROM hook_thread_sessions WHERE hook_id = $1::uuid AND last_used_at < now() - interval '30 days'")
            .bind(&hook.id).execute(db).await.map_err(e)?;
        (s, true)
    } else {
        let s: Option<String> = sqlx::query_scalar(
            "UPDATE hook_thread_sessions SET last_used_at = now() WHERE hook_id = $1::uuid AND thread_key = $2 RETURNING session_id::text",
        )
        .bind(&hook.id).bind(key).fetch_optional(db).await.map_err(e)?;
        // ponytail: ended between insert and update (only a concurrent
        // `endThread` does that, and it is not ported): fail, Node retries once.
        (
            s.ok_or_else(|| {
                format!(
                    "Thread {key} of hook {} could not be claimed or read back",
                    hook.id
                )
            })?,
            false,
        )
    };
    if !owns(db, &session, &hook.user_id).await.map_err(e)? {
        return Err(format!(
            "Thread session {session} of hook {} belongs to another user",
            hook.id
        ));
    }
    // The first turn creates the row in Node (`resolveSession`); a deleted
    // session is recreated under the same id.
    create_hook_session(db, &session, hook).await.map_err(e)?;
    Ok(Some(Thread {
        key: Some(key.to_owned()),
        session: Some(session),
        created,
        reason: None,
    }))
}

/// A queued run the user's `/stop` dropped before it started.
fn dropped(hook: &str, session: &str, reason: String) -> ActionResult {
    tracing::info!(hook_id = %hook, session_id = %session, "Queued hook turn dropped by stop");
    halt(Halt::DroppedByStop);
    ActionResult {
        success: false,
        data: Some(json!({ "droppedByStop": true })),
        error: Some(reason),
    }
}

/// Selects the run's project folder at the head of its session's queue.
type Assign = Arc<dyn Fn() -> BoxFuture<'static, Result<(), NotAssigned>> + Send + Sync>;

/// A run whose folder was not selected: a refused one is a failure of the
/// schedule, a busy session one that did not start and may run later.
fn not_assigned(why: &NotAssigned) -> ActionResult {
    if matches!(why, NotAssigned::Busy(_)) {
        halt(Halt::NotStarted);
    }
    failed(why.message())
}

/// `executeSpawnAgent` for a schedule (or a manually fired) hook.
#[allow(clippy::too_many_lines)]
pub(crate) async fn spawn_agent(
    db: &PgPool,
    config: &Value,
    ctx: &Value,
    now: DateTime<Utc>,
) -> ActionResult {
    let Some((hook, trigger)) = current() else {
        return failed("spawn_agent runs only for a stored hook");
    };
    // The heartbeat tick runs a role heartbeat itself (crate::cron::heartbeat);
    // anything else that reaches here is refused before it mints a session.
    if trigger == "heartbeat" {
        let role = hook
            .trigger_config
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| !js::trim(r).is_empty());
        return failed(if role {
            "A role heartbeat runs only from the heartbeat schedule, after its gate"
        } else {
            "Personal heartbeat checks run in the background, not as chat or General turns"
        });
    }
    // An event's text (a webhook payload, a message, an agent or tool
    // result) reaches the prompt only fenced as untrusted, with the flow
    // guard's taint: not ported, so such a spawn fails closed.
    if ["webhook", "message", "agent", "tool"]
        .iter()
        .any(|k| ctx.get(*k).is_some())
    {
        return failed(format!(
            "spawn_agent on a {trigger} event does not run in the Rust backend yet: untrusted event fencing is not ported"
        ));
    }
    let orchestrated = truthy(config.get("orchestrated"));
    let read_only = config.get("readOnly") == Some(&Value::Bool(true));
    if read_only && !orchestrated {
        return failed(
            "A read-only hook runs through the root agent: set \"orchestrated\": true (Route through rootAgent).",
        );
    }
    let Some(state) = state() else {
        return failed("agent runtime not ready");
    };
    let Some(host) = state.agents.get().cloned() else {
        return failed("agent runtime not ready");
    };
    let thread = match resolve_thread(db, config, ctx, &hook).await {
        Ok(t) => t,
        Err(e) => return failed(e),
    };
    let session = match thread.as_ref().and_then(|t| t.session.clone()) {
        Some(s) => s,
        None => match hook_session(db, &hook).await {
            Ok(Some(s)) => s,
            Ok(None) => {
                return failed(format!(
                    "Hook {} was deleted before its first run started",
                    hook.id
                ));
            }
            Err(e) => return failed(e.to_string()),
        },
    };
    let thread_data = thread.as_ref().map(Thread::data);
    let user = hook.user_id.clone();
    let stop = RUN.try_with(|r| r.stop.clone()).unwrap_or_default();
    // Owner configuration, not a template: used as written.
    let folder = match config.get("projectPath") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) if js::trim(p).is_empty() => None,
        Some(Value::String(p)) if js::trim(p).starts_with('/') => Some(js::trim(p)),
        Some(_) => return failed("projectPath must be an absolute folder path"),
    };
    // Chosen at the head of the session's queue: earlier turns keep theirs.
    let mut assign: Option<Assign> = None;
    if let Some(folder) = folder {
        // The first turn creates a fresh session's row; the project needs it now.
        if let Err(e) = create_hook_session(db, &session, &hook).await {
            return failed(e.to_string());
        }
        let ws = match workspace(db, Some(&session), &user).await {
            Ok(w) => w,
            Err(e) => return failed(e.to_string()),
        };
        assign = Some(Arc::new({
            let (state, user, session) = (Arc::clone(&state), user.clone(), session.clone());
            let folder = folder.to_owned();
            move || {
                let (state, user, session) = (Arc::clone(&state), user.clone(), session.clone());
                let (ws, folder) = (ws.clone(), folder.clone());
                Box::pin(async move {
                    crate::project_folder::assign(&state, &user, ws.as_deref(), &session, &folder)
                        .await
                })
            }
        }));
    }
    let mut prompt = match template(config, "agentPrompt", "", ctx, now) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let hours = js_number(config.get("awayDigestHours"));
    if hours.is_finite()
        && hours > 0.0
        && let Some(digest) = away_digest(&state, &user, hours, now).await
    {
        prompt = format!("{digest}\n\n{prompt}");
    }
    // A read-only turn is told what it may do (`withReadOnly`).
    if read_only {
        prompt = format!(
            "{prompt}\n\n{}",
            octipus_tools::read_only_turn::instructions(&user)
        );
    }
    // A scheduled turn is told how to end when it failed or has no news.
    let scheduled = orchestrated && trigger == "schedule";
    let quiet = schedule_guard::may_stay_quiet(config);
    // A schedule context carries no message: the turn runs on the prompt.
    let message = prompt.clone();

    if orchestrated {
        // Why the folder was not selected.
        let refused = Arc::new(std::sync::OnceLock::<NotAssigned>::new());
        // The chat's running turn is this one.
        let begun = Arc::new(AtomicBool::new(false));
        let prepare: octipus_agent::service::BeforeStart = {
            let (refused, begun, stop) = (Arc::clone(&refused), Arc::clone(&begun), stop.clone());
            Arc::new(move || {
                begun.store(true, Ordering::SeqCst);
                let (run, refused) = (assign.as_ref().map(|a| a()), Arc::clone(&refused));
                let stop = stop.clone();
                Box::pin(async move {
                    if stop.is_cancelled() {
                        return Err(STOPPED.into());
                    }
                    let Some(run) = run else { return Ok(()) };
                    run.await.map_err(|why| {
                        let message = why.message().to_owned();
                        refused.get_or_init(|| why);
                        message
                    })
                })
            })
        };
        let turn = host.service.handle_message(
            &session,
            &user,
            &message,
            MessageOptions {
                channel: Some("hook".into()),
                read_only,
                unattended: true,
                internal: octipus_agent::service::InternalTurn {
                    prepare: Some(prepare),
                    hook_id: Some(hook.id.clone()),
                    ..octipus_agent::service::InternalTurn::default()
                },
                closing: scheduled.then(|| schedule_guard::instructions(quiet)),
                ..MessageOptions::default()
            },
        );
        // Waiting in the chat's queue it just leaves; once it runs, the mark
        // also reaches an agent that is only being started.
        let stopped = async {
            stop.cancelled().await;
            if begun.load(Ordering::SeqCst) {
                drop(host.service.turns.stop_running(&user, Some(&session)));
                std::future::pending::<()>().await;
            }
        };
        let turn = tokio::select! {
            turn = turn => turn,
            () = stopped => return dropped(&hook.id, &session, STOPPED.into()),
        };
        if let Some(why) = refused.get() {
            return not_assigned(why);
        }
        let r = match turn {
            Ok(r) => r,
            Err(cancelled) => return dropped(&hook.id, &session, cancelled.reason),
        };
        let slice = |s: &str| s[..js::utf16_to_byte(s, 1000)].to_owned();
        if r.not_started {
            tracing::warn!(hook_id = %hook.id, session_id = %session, error = %r.response, "Orchestrated hook turn refused before any agent started");
            halt(Halt::NotStarted);
            return ActionResult {
                success: false,
                data: Some(json!({ "orchestrated": true })),
                error: Some(slice(&r.response)),
            };
        }
        let (answer, closing) = if scheduled {
            schedule_guard::closing(&r.response, quiet)
        } else {
            (r.response.as_str(), Closing::Answer)
        };
        let tell = match closing {
            Closing::Answer => true,
            Closing::NoUpdate => false,
            // Once per streak, like the `schedule_failed` notice.
            Closing::Failed(_) => !failing(db, &hook.id).await,
        };
        // A read-only turn's answer stays in its session: `send_to_user` is
        // its only way out.
        if tell
            && !read_only
            && (truthy(config.get("notifyRoot")) || truthy(config.get("notifyOwner")))
            && !answer.is_empty()
        {
            tokio::spawn(notify_owner_with_result(
                db.clone(),
                user.clone(),
                session.clone(),
                answer.to_owned(),
            ));
        }
        let outcome = r.outcome.map(octipus_agent::root_turn::TurnOutcome::as_str);
        let failed_turn = matches!(outcome, Some("failed" | "cancelled"));
        let mut data = Map::new();
        if let Some(id) = &r.agent_id {
            data.insert("agentId".into(), id.clone().into());
        }
        data.insert("response".into(), answer.into());
        if closing == Closing::NoUpdate {
            data.insert("noUpdate".into(), true.into());
        }
        data.insert("orchestrated".into(), true.into());
        if read_only {
            data.insert("readOnly".into(), true.into());
        }
        data.insert("outcome".into(), outcome.map_or(Value::Null, Value::from));
        if let Some(t) = &thread_data {
            data.insert("thread".into(), t.clone());
        }
        if let (false, Closing::Failed(why)) = (failed_turn, closing) {
            data.insert("outcome".into(), "failed".into());
            return ActionResult {
                success: false,
                error: Some(slice(&why)),
                data: Some(Value::Object(data)),
            };
        }
        return ActionResult {
            success: !failed_turn,
            error: failed_turn.then(|| {
                let text = if r.response.is_empty() {
                    format!("The agent turn {}", outcome.unwrap_or_default())
                } else {
                    r.response.clone()
                };
                slice(&text)
            }),
            data: Some(Value::Object(data)),
        };
    }

    // Direct spawn: a General worker with the prompt as its system prompt.
    // It runs outside the queue, but one that names a folder takes its turn
    // there until the worker runs, so no other turn's folder is moved.
    let mut place = None;
    if let Some(assign) = assign {
        let owner = octipus_agent::service::TurnOptions {
            owner: Some(user.clone()),
            ..octipus_agent::service::TurnOptions::default()
        };
        let mut reserved = host.service.turns.reserve(&session, owner);
        let ready = tokio::select! {
            ready = reserved.ready() => ready.map_err(|cancelled| cancelled.reason),
            () = stop.cancelled() => Err(STOPPED.into()),
        };
        if let Err(reason) = ready {
            return dropped(&hook.id, &session, reason);
        }
        if let Err(why) = assign().await {
            return not_assigned(&why);
        }
        place = Some(reserved);
    }
    let ws = match workspace(db, Some(&session), &user).await {
        Ok(w) => w,
        Err(e) => return failed(e.to_string()),
    };
    let topic = config
        .get("agentTopic")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or("general")
        .to_owned();
    let registry = ModelRegistry::new(db.clone());
    let who = Requester {
        user_id: Some(&user),
        in_space: false,
        space_role: None,
        sponsor: None,
        workspace: ws.as_deref(),
        role: Some("general"),
    };
    let row = match config
        .get("agentModel")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    {
        Some(name) => resolve_by_name(&registry, &|_| false, who, &user, name)
            .await
            .map_err(octipus_models::workspace::ResolveError::from),
        None => resolve_by_topic(&registry, &|_| false, who, &topic, false, true).await,
    };
    let row = match row {
        Ok(Some(r)) => r,
        Ok(None) => return failed(format!("No model bound to topic '{topic}'")),
        Err(e) => return failed(e.to_string()),
    };
    // The hook runs its owner's task for its owner: the context hooks run
    // against it as for any agent start, before the model is settled. A
    // passage they show can raise the session to a local-only level: the
    // worker then runs on a local model or the action fails with the reason
    // (Node respawns on `modelMayServe`; here the model is chosen after).
    let hooks = if message.is_empty() {
        crate::context_turns::Outcome::default()
    } else {
        crate::context_turns::context_for_agent_start(
            &state,
            crate::context_turns::Start {
                event: "worker_start",
                user_id: user.clone(),
                workspace_id: ws.clone(),
                session_id: session.clone(),
                query: message.clone(),
                role: Some("general".into()),
                channel: Some("hook".into()),
                access_on_start: true,
            },
        )
        .await
    };
    let row = match crate::routes::voice::speech::Speech::new(&state) {
        Ok(sp) => {
            crate::gateway::handlers::compaction::local_row_instead(
                &state,
                &sp,
                row,
                &session,
                true,
                Some(&user),
            )
            .await
        }
        Err(e) => Err(e.to_string()),
    };
    let row = match row {
        Ok(r) => r,
        Err(e) => {
            if let Some(turn) = hooks.turn {
                turn.finish_later(db, None, None, "error");
            }
            return failed(e);
        }
    };
    let spec = crate::agent_host::WorkerSpec {
        session_id: session.clone(),
        user_id: user.clone(),
        workspace_id: ws,
        topic,
        row,
        system_prompt: Some(prompt),
        asked: crate::turn_tools::Asked::Nobody,
    };
    if stop.is_cancelled() {
        return dropped(&hook.id, &session, STOPPED.into());
    }
    let handle = match host.spawn_worker(spec).await {
        Ok(h) => h,
        Err(e) => {
            // ponytail: every spawn refusal counts as the capacity refusal
            // (`isCapacityRefusal`); the concurrency cap is the one in Rust.
            tracing::warn!(hook_id = %hook.id, session_id = %session, err = %e, "Hook spawn refused before any agent started");
            halt(Halt::NotStarted);
            if let Some(turn) = hooks.turn {
                turn.finish_later(db, None, None, "error");
            }
            return failed(e);
        }
    };
    let agent_id = handle.id();
    if !message.is_empty() {
        let asked = message.clone();
        host.run_worker_with(Arc::clone(&handle), message, hooks)
            .await;
        drop(place);
        let notify = truthy(config.get("notifyOwner"));
        let (db, manager) = (db.clone(), host.manager().clone());
        let id = agent_id.clone();
        tokio::spawn(async move {
            if let Some(result) = completed_result(&manager, &id).await {
                // A worker writes no transcript, and a reply in the run's
                // session needs one.
                if let Err(err) = record_exchange(&db, &session, &asked, &result).await {
                    tracing::warn!(%err, session_id = %session, "Could not store a hook run's result");
                }
                if notify {
                    notify_owner_with_result(db, user, session, result).await;
                }
            }
        });
    }
    ActionResult {
        success: true,
        data: Some(match thread_data {
            Some(t) => json!({ "agentId": agent_id, "thread": t }),
            None => json!({ "agentId": agent_id }),
        }),
        error: None,
    }
}

/// The `complete` event's result of `agent_id` once it ends (30 min at most).
/// Store what a directly spawned worker was asked and answered in its session:
/// a prompt nobody typed, and an agent's answer (`directReply`).
async fn record_exchange(
    db: &PgPool,
    session: &str,
    asked: &str,
    answered: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    for (role, content) in [("user", asked), ("assistant", answered)] {
        // Postgres text takes no NUL. `clock_timestamp` keeps the two in order.
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, metadata, created_at)
             VALUES ($1::uuid, $2::message_role, $3,
                     CASE WHEN $2 = 'user' THEN '{\"automated\":true}'::jsonb
                          ELSE '{\"directReply\":true}' END,
                     clock_timestamp())",
        )
        .bind(session)
        .bind(role)
        .bind(content.replace('\0', ""))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE sessions SET updated_at = now() WHERE id = $1::uuid")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

async fn completed_result(
    manager: &octipus_agent::agent_manager::AgentManager,
    agent_id: &str,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_mins(30);
    while tokio::time::Instant::now() < deadline {
        for e in manager.events(agent_id, 0) {
            if e.event.kind == octipus_agent::agent_manager::AgentEventKind::Complete {
                return e
                    .event
                    .data
                    .get("result")
                    .and_then(Value::as_str)
                    .filter(|r| !r.is_empty())
                    .map(str::to_owned);
            }
            if matches!(
                e.event.kind,
                octipus_agent::agent_manager::AgentEventKind::Error
            ) {
                return None;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    None
}

// ── execute_tool ────────────────────────────────────────────────────────

/// `executeTool`: the tool function as the hook owner, unattended, in the
/// hook's session when it is the owner's.
pub(crate) async fn execute_tool(
    db: &PgPool,
    config: &Value,
    ctx: &Value,
    now: DateTime<Utc>,
) -> ActionResult {
    let (Some(tool), Some(action)) = (config.get("toolId"), config.get("toolAction")) else {
        return failed("Tool ID and action required");
    };
    if !truthy(Some(tool)) || !truthy(Some(action)) {
        return failed("Tool ID and action required");
    }
    let (tool, action) = (js_str(tool), js_str(action));
    let Some((hook, _)) = current() else {
        return failed("execute_tool runs only for a stored hook");
    };
    let Some(state) = state() else {
        return failed("tool runtime not ready");
    };
    let Some(native) = state.native.as_ref() else {
        return failed("tool runtime not ready");
    };
    if let Some(owner) = crate::routes::modules::modules()
        .iter()
        .find(|m| m.tools.contains(&tool))
        && !crate::routes::tool_registry::enabled_modules(native)
            .await
            .contains(owner.id.as_str())
    {
        return failed(format!(
            "The {} module is switched off on this install, so its tools are not available. Do not retry; an admin turns it on in Settings → Modules.",
            owner.title
        ));
    }
    let mut params = Map::new();
    if let Some(Value::Object(p)) = config.get("toolParams") {
        for (k, v) in p {
            let v = match v {
                Value::String(s) => interpolate(s, ctx, now).into(),
                v => v.clone(),
            };
            params.insert(k.clone(), v);
        }
    }
    let own = match stored_session(db, &hook.id).await {
        Ok(Some(Some(s))) => match owns(db, &s, &hook.user_id).await {
            Ok(true) => Some(s),
            Ok(false) => None,
            Err(e) => return failed(e.to_string()),
        },
        Ok(Some(None)) => None,
        Ok(None) => {
            return failed(format!(
                "Hook {} was deleted before its run started",
                hook.id
            ));
        }
        Err(e) => return failed(e.to_string()),
    };
    let ws = match workspace(db, own.as_deref(), &hook.user_id).await {
        Ok(w) => w,
        Err(e) => return failed(e.to_string()),
    };
    let Some(settings) = native.settings().current().await else {
        return failed("settings unavailable");
    };
    let turn = crate::turn_tools::Turn {
        agent: crate::turn_tools::AgentRef::Fixed(format!("hook-{}", uuid::Uuid::new_v4())),
        user_id: hook.user_id.clone(),
        session_id: own.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        workspace_id: ws,
        role: "general".into(),
        root: false,
        topic: Some("hook".into()),
        model_name: Some("default".into()),
        funding: Some("own".into()),
        trigger: "schedule".into(),
        asked: crate::turn_tools::Asked::Nobody,
        companion_revision: None,
    };
    if crate::routes::tools::trusted_extensions(native, &settings.service) {
        return failed(format!(
            "Tool \"{tool}__{action}\" refused: {}.",
            crate::routes::tools::EXTENSION_HOOKS_REFUSAL
        ));
    }
    match crate::turn_tools::direct_call(&state, native, &settings, turn, &tool, &action, params)
        .await
    {
        Err(e) => failed(e),
        Ok(None) if crate::routes::tool_registry::get(&tool).is_none() => {
            failed(format!("Tool not found: {tool}"))
        }
        Ok(None) => failed(format!("Tool not found: {tool}.{action}")),
        Ok(Some(Ok(result))) => ActionResult {
            success: true,
            data: Some(result).filter(|r| !r.is_null()),
            error: None,
        },
        Ok(Some(Err(e))) => failed(e.message()),
    }
}

#[cfg(test)]
#[path = "schedule_actions_pg_tests.rs"]
mod pg_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_targets_parse_like_node() {
        assert_eq!(
            parse_channel_target(" telegram : 42 "),
            Some(("telegram".into(), "42".into()))
        );
        assert_eq!(parse_channel_target(":42"), None);
        assert_eq!(parse_channel_target("telegram:"), None);
        let c = json!({"notifyChannels": ["slack:C1", "bad", 7], "channelType": "telegram", "channelId": 9});
        assert_eq!(
            explicit_targets(&c),
            [
                ("slack".to_owned(), "C1".to_owned()),
                ("telegram".to_owned(), "9".to_owned())
            ]
        );
        assert!(explicit_targets(&json!({"channelType": "telegram", "channelId": ""})).is_empty());
    }

    #[test]
    fn digest_hours_follow_js_number() {
        assert!((js_number(Some(&json!("24"))) - 24.0).abs() < f64::EPSILON);
        assert!((js_number(Some(&json!(true))) - 1.0).abs() < f64::EPSILON);
        assert!(js_number(Some(&json!("x"))).is_nan());
        assert!(js_number(None).is_nan());
        assert!(js_number(Some(&json!(null))).abs() < f64::EPSILON);
    }
}
