//! The `channels` tag: the caller's group channels (`groupChannelRoutes` of
//! src/api/routes/group-channels.ts over src/channels/group-channels.ts and
//! group-bridge.ts) and the Teams and `WhatsApp` webhooks
//! (src/api/routes/teams-webhook.ts, whatsapp-webhook.ts) over the
//! [`registry`].

pub(crate) mod approvals;
pub(crate) mod continues;
pub(crate) mod delivery;
pub(crate) mod discord;
pub(crate) mod email;
pub(crate) mod group;
pub(crate) mod group_steer;
pub(crate) mod group_store;
pub(crate) mod inbound;
pub(crate) mod mattermost;
pub(crate) mod media;
#[cfg(test)]
mod media_tests_pg;
pub(crate) mod permission_prompts;
pub(crate) mod registry;
pub(crate) mod relay;
pub(crate) mod slack;
pub(crate) mod teams;
pub(crate) mod telegram;
#[cfg(test)]
mod tests_pg;
pub(crate) mod whatsapp;

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use super::notes::{body_object, rows, utf16_len};
use super::notifications::query_map;
use super::spaces::{self, Read, Refusal, can, done, iso, refuse, require_can};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};
use crate::{AppState, NativeRoute};

/// `GROUP_CHANNEL_MODES`.
const MODES: [&str; 3] = ["mention", "listen", "proactive"];
/// `MAIN_THREAD` of src/channels/group-handler.ts.
const MAIN_THREAD: &str = "main";
/// `BIND_ACKNOWLEDGEMENT`.
const BIND_ACKNOWLEDGEMENT: &str = "Everyone in this channel can read what the room shows: every post and every answer of the space's agent in the room is posted in the channel's thread.";

/// `externalChannelsEnabled()`: `OCTIPUS_CHANNELS=off` keeps the outside
/// adapters and the delivery retry loop out of this process.
pub(crate) fn external_enabled(env: &octipus_core::config::Env) -> bool {
    !crate::policy::current().channels_off
        && env
            .get("OCTIPUS_CHANNELS")
            .is_none_or(|v| !v.trim().eq_ignore_ascii_case("off"))
}

/// A channel setting as `loadRuntimeConfig` (src/config/runtime-loader.ts)
/// resolves it: a secret with a vault name is the system vault entry, never
/// the stored setting (a vault miss or error falls through to the
/// environment); any other setting is the stored value, then the
/// environment variable.
async fn credential(state: &AppState, key: &str, env: &str, vault: Option<&str>) -> Option<String> {
    let native = state.native.as_ref()?;
    let from_env = || state.env().get(env).filter(|v| !v.is_empty()).cloned();
    if let Some(name) = vault {
        if let Ok(keys) = native.vault_keys().await
            && let Ok(Some(v)) = super::vault::get_by_name(&native.db, &keys, "system", name).await
            && !v.is_empty()
        {
            return Some(v);
        }
        return from_env();
    }
    let stored =
        native
            .settings()
            .current()
            .await
            .and_then(|snap| match snap.service.get(key)? {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Array(a) => Some(
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(","),
                ),
                _ => None,
            });
    stored.or_else(from_env)
}

/// Boot (`initializeChannels` + `startDeliveryQueue`, src/index.ts): the
/// configured outside adapters register and connect, and the
/// `channel_deliveries` retry loop runs.
pub(crate) async fn start(state: Arc<AppState>) {
    let Ok(db) = state.db().cloned() else {
        return;
    };
    // Not a chat adapter: its own policy switch, not OCTIPUS_CHANNELS.
    crate::hosted_relay::spawn(&state);
    if !external_enabled(state.env()) {
        crate::hosted_relay::CHANNELS_STARTED.store(true, std::sync::atomic::Ordering::Release);
        tracing::warn!(
            "OCTIPUS_CHANNELS=off or the policy file: outside chat adapters (Telegram, Slack, Discord, Mattermost, Teams, WhatsApp, email) are not started in this process"
        );
        return;
    }
    email::start(&state).await;
    let weak = Arc::downgrade(&state);
    let mut started = Vec::new();
    if let Some(token) = credential(
        &state,
        "telegram.botToken",
        "TELEGRAM_BOT_TOKEN",
        Some("telegram_bot_token"),
    )
    .await
    {
        let allowed = credential(
            &state,
            "telegram.allowedUsers",
            "TELEGRAM_ALLOWED_USERS",
            None,
        )
        .await
        .map(|s| {
            s.split(',')
                .map(|u| u.trim().to_owned())
                .filter(|u| !u.is_empty())
                .collect()
        })
        .unwrap_or_default();
        let t = telegram::Telegram::new(token, allowed, None, weak.clone());
        registry::register(t.clone());
        tokio::spawn(t.poll());
        started.push("telegram");
    } else if let Some((token, base)) = crate::hosted_relay::telegram(&state).await {
        // The relay's shared bot: the relay forwards only chats linked to this
        // install, so no allow-list; an unbound user gets the link help.
        let t = telegram::Telegram::new(
            token,
            std::collections::HashSet::default(),
            Some(base),
            weak.clone(),
        );
        registry::register(t.clone());
        tokio::spawn(t.poll());
        crate::hosted_relay::TELEGRAM_ACTIVE.store(true, std::sync::atomic::Ordering::Release);
        started.push("telegram (relay)");
    }
    if let Some(bot) = credential(
        &state,
        "slack.botToken",
        "SLACK_BOT_TOKEN",
        Some("slack_bot_token"),
    )
    .await
    {
        if let Some(app) = credential(
            &state,
            "slack.appToken",
            "SLACK_APP_TOKEN",
            Some("slack_app_token"),
        )
        .await
        {
            let s = slack::Slack::new(bot, app, None, weak.clone());
            registry::register(s.clone());
            tokio::spawn(s.run());
            started.push("slack");
        } else {
            tracing::warn!("Slack tokens not configured");
        }
    } else if let Some((token, base)) = crate::hosted_relay::slack(&state).await {
        // The relay's shared app: events come through the relay poll.
        let s = slack::Slack::relayed(token, &base, weak.clone());
        registry::register(s.clone());
        tokio::spawn(s.run());
        crate::hosted_relay::SLACK_ACTIVE.store(true, std::sync::atomic::Ordering::Release);
        started.push("slack (relay)");
    }
    if start_discord(&state, weak.clone()).await {
        started.push("discord");
    }
    if start_mattermost(&state, weak.clone()).await {
        started.push("mattermost");
    }
    if start_whatsapp(&state, weak.clone()).await {
        started.push("whatsapp");
    }
    if start_teams(&state, &db, weak.clone()).await {
        started.push("teams");
    }
    tracing::info!(registered = ?started, "Channels initialized");
    crate::hosted_relay::CHANNELS_STARTED.store(true, std::sync::atomic::Ordering::Release);
    tokio::spawn(delivery::run(db));
}

/// The Discord adapter, registered when the bot token is set.
async fn start_discord(state: &AppState, weak: std::sync::Weak<AppState>) -> bool {
    let token = credential(
        state,
        "discord.botToken",
        "DISCORD_BOT_TOKEN",
        Some("discord_bot_token"),
    )
    .await;
    let Some(token) = token else {
        return false;
    };
    let d = discord::Discord::new(token, None, weak);
    registry::register(d.clone());
    tokio::spawn(d.run());
    true
}

/// The Mattermost adapter, registered when the server's address and the bot
/// token are set.
async fn start_mattermost(state: &AppState, weak: std::sync::Weak<AppState>) -> bool {
    let url = credential(state, "mattermost.url", "MATTERMOST_URL", None).await;
    let token = credential(
        state,
        "mattermost.botToken",
        "MATTERMOST_BOT_TOKEN",
        Some("mattermost_bot_token"),
    )
    .await;
    match (url, token) {
        (Some(url), Some(token)) if url.starts_with("http://") || url.starts_with("https://") => {
            if url.starts_with("http://") {
                tracing::warn!(
                    "Mattermost is set to an http:// address: the bot token and every message cross the network unencrypted"
                );
            }
            let m = mattermost::Mattermost::new(&url, token, weak);
            registry::register(m.clone());
            tokio::spawn(m.run());
            true
        }
        (None, None) => false,
        _ => {
            tracing::warn!(
                "Mattermost needs both a server address (http:// or https://) and a bot token"
            );
            false
        }
    }
}

/// The `WhatsApp` adapter, registered when its access token and phone number
/// id are set.
async fn start_whatsapp(state: &AppState, weak: std::sync::Weak<AppState>) -> bool {
    if let Some(token) = credential(
        state,
        "whatsapp.accessToken",
        "WHATSAPP_ACCESS_TOKEN",
        Some("whatsapp_access_token"),
    )
    .await
    {
        if let Some(phone) = credential(
            state,
            "whatsapp.phoneNumberId",
            "WHATSAPP_PHONE_NUMBER_ID",
            None,
        )
        .await
        {
            let verify =
                credential(state, "whatsapp.verifyToken", "WHATSAPP_VERIFY_TOKEN", None).await;
            let secret = credential(
                state,
                "whatsapp.appSecret",
                "WHATSAPP_APP_SECRET",
                Some("whatsapp_app_secret"),
            )
            .await;
            registry::register(whatsapp::WhatsApp::new(
                token, phone, verify, secret, None, weak,
            ));
            return true;
        }
        tracing::warn!("WhatsApp access token or phone number ID not configured");
    }
    false
}

/// The Teams adapter, registered when `teams.appId` is set (`isEnabled`);
/// without an app password it stays registered but not connected.
async fn start_teams(state: &AppState, db: &PgPool, weak: std::sync::Weak<AppState>) -> bool {
    let Some(app_id) = credential(state, "teams.appId", "TEAMS_APP_ID", None).await else {
        return false;
    };
    let password = credential(
        state,
        "teams.appPassword",
        "TEAMS_APP_PASSWORD",
        Some("teams_app_password"),
    )
    .await;
    let tenant = credential(state, "teams.tenantId", "TEAMS_TENANT_ID", None).await;
    teams::ensure_loaded(db).await;
    registry::register(teams::Teams::new(app_id, password, tenant, None, weak));
    true
}

/// Shutdown: every outside adapter disconnects.
pub(crate) fn stop() {
    crate::hosted_relay::stop();
    crate::hosted_relay::TELEGRAM_ACTIVE.store(false, std::sync::atomic::Ordering::Release);
    crate::hosted_relay::SLACK_ACTIVE.store(false, std::sync::atomic::Ordering::Release);
    for kind in delivery::EXTERNAL {
        registry::unregister(kind);
    }
}

/// The `channels` tag's routes, for the native table.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("channels"),
    };
    vec![
        (r("GET", "/api/me/group-channels"), get(list)),
        // Elysia's `/` under the prefix also answers the trailing slash.
        (r("GET", "/api/me/group-channels/"), get(list)),
        (r("PATCH", "/api/me/group-channels/{id}"), patch(update)),
        (r("DELETE", "/api/me/group-channels/{id}"), delete(remove)),
        (r("POST", "/api/me/group-channels/{id}/bind"), post(bind)),
        (
            r("DELETE", "/api/me/group-channels/{id}/bind"),
            delete(unbind),
        ),
        (
            r("POST", "/api/channels/teams/webhook"),
            post(teams_webhook),
        ),
        (
            r("GET", "/api/channels/whatsapp/webhook"),
            get(whatsapp_verify),
        ),
        (
            r("POST", "/api/channels/whatsapp/webhook"),
            post(whatsapp_webhook),
        ),
    ]
}

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn not_found() -> Reply {
    error(StatusCode::NOT_FOUND, "Group channel not found")
}

/// The caller, or 401 `Authentication required`.
fn caller(p: &Principal) -> Result<&str, Reply> {
    p.user
        .as_ref()
        .map(|u| u.id.as_str())
        .ok_or_else(|| error(StatusCode::UNAUTHORIZED, "Authentication required"))
}

/// `params: t.Object({ id: t.String({ pattern: UUID_PATTERN }) })`.
fn uuid_param(id: &str) -> Result<(), Failure> {
    if is_uuid(id) {
        Ok(())
    } else {
        Err(Failure::Validation("params".into()))
    }
}

/// A `group_channels` row aliased `g`, in schema order, as JSON text.
fn group_json() -> String {
    format!(
        "json_build_object('id', g.id, 'channelType', g.channel_type, 'channelId', g.channel_id,
           'label', g.label, 'ownerUserId', g.owner_user_id, 'mode', g.mode,
           'quietHoursStart', g.quiet_hours_start, 'quietHoursEnd', g.quiet_hours_end,
           'timezone', g.timezone, 'maxUnpromptedPerDay', g.max_unprompted_per_day,
           'minMinutesBetween', g.min_minutes_between, 'lastUnpromptedAt', {},
           'unpromptedDay', g.unprompted_day, 'unpromptedCount', g.unprompted_count,
           'workspaceId', g.workspace_id, 'listenIn', g.listen_in, 'createdAt', {}, 'updatedAt', {})::text",
        iso("g.last_unprompted_at"),
        iso("g.created_at"),
        iso("g.updated_at"),
    )
}

fn one(text: Option<String>) -> Result<Option<Value>, Failure> {
    Ok(match text {
        Some(t) => rows(&[t])?.pop(),
        None => None,
    })
}

/// `audit()` of src/channels/group-channels.ts: logged, never fatal.
async fn group_audit(db: &PgPool, actor: &str, group: &Value, extra: Value) {
    let mut details = json!({
        "channelType": group["channelType"],
        "channelId": group["channelId"],
        "ownerUserId": group["ownerUserId"],
    });
    if let (Value::Object(d), Value::Object(e)) = (&mut details, extra) {
        d.extend(e);
    }
    let id = group["id"].as_str().unwrap_or_default();
    if let Err(err) = sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, 'settings_changed', 'group_channel', $2, $3::jsonb)",
    )
    .bind(actor)
    .bind(id)
    .bind(details.to_string())
    .execute(db)
    .await
    {
        tracing::error!(%err, group_channel_id = id, "group channel audit log failed");
    }
}

// ── /api/me/group-channels ───────────────────────────────────────────────

/// A channel, its owner's name and state, its space's name, its feedback.
type ViewRow = (String, String, bool, Option<String>, i64, i64);

/// `GET /api/me/group-channels`: `listGroupChannelsForOwner`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match caller(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let db = state.db()?;
    let list: Vec<ViewRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {}, u.username, u.is_active,
           (SELECT w.name FROM workspaces w WHERE w.id = g.workspace_id),
           (SELECT count(*) FROM group_channel_feedback f WHERE f.group_channel_id = g.id AND f.value = 1),
           (SELECT count(*) FROM group_channel_feedback f WHERE f.group_channel_id = g.id AND f.value = -1)
         FROM group_channels g JOIN users u ON u.id = g.owner_user_id
         WHERE g.owner_user_id = $1::uuid
         ORDER BY g.created_at",
        group_json()
    )))
    .bind(user)
    .fetch_all(db)
    .await?;
    let mut out = vec![];
    for (text, owner, active, space, up, down) in list {
        let mut view = one(Some(text))?.unwrap_or(Value::Null);
        if let Value::Object(m) = &mut view {
            m.insert("ownerName".into(), owner.into());
            m.insert("ownerActive".into(), active.into());
            m.insert("spaceName".into(), space.map_or(Value::Null, Value::from));
            m.insert("feedback".into(), json!({ "up": up, "down": down }));
        }
        out.push(view);
    }
    Ok(Reply::ok(json!({ "groupChannels": out })))
}

/// The settings patch (`t.Object`, no extra keys).
fn settings_patch(b: &Map<String, Value>) -> Result<(), Failure> {
    let int_in = |v: &Value, lo: f64, hi: f64| {
        v.as_f64()
            .is_some_and(|n| n.fract() == 0.0 && n >= lo && n <= hi)
    };
    for (k, v) in b {
        let ok = match k.as_str() {
            "mode" => v.as_str().is_some_and(|m| MODES.contains(&m)),
            "quietHoursStart" | "quietHoursEnd" => v.is_null() || int_in(v, 0.0, 23.0),
            "timezone" => v.as_str().is_some_and(|t| (1..=64).contains(&utf16_len(t))),
            "maxUnpromptedPerDay" => int_in(v, 1.0, 48.0),
            "minMinutesBetween" => int_in(v, 10.0, 1440.0),
            "listenIn" => v.is_boolean(),
            _ => false,
        };
        if !ok {
            return Err(Failure::Validation("body".into()));
        }
    }
    Ok(())
}

/// `isTimeZone` (`Intl.DateTimeFormat`).
// ponytail: Postgres' zone list stands in for ICU's (as the admin route);
// aliases only one of them knows differ.
async fn known_zone(db: &PgPool, tz: &str) -> Result<bool, sqlx::Error> {
    if tz.starts_with("posix/") || tz.starts_with("right/") {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_timezone_names WHERE name = $1)")
        .bind(tz)
        .fetch_one(db)
        .await
}

/// `PATCH /api/me/group-channels/{id}`: `updateGroupChannelSettings`, owner
/// only (even for an admin).
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let patch = body_object(&bytes)?;
    settings_patch(&patch)?;
    let user = match caller(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let db = state.db()?;
    let bad = |m: &str| Ok(error(StatusCode::BAD_REQUEST, m));
    let (start, end) = (patch.get("quietHoursStart"), patch.get("quietHoursEnd"));
    if start.map(Value::is_null) != end.map(Value::is_null) || start.is_some() != end.is_some() {
        return bad("Set both quiet-hour bounds, or clear both");
    }
    if let Some(tz) = patch.get("timezone").and_then(Value::as_str)
        && !known_zone(db, tz).await?
    {
        return bad("Unknown time zone");
    }
    if patch.is_empty() {
        return bad("Nothing to change");
    }
    let cols = [
        ("mode", "mode", "text"),
        ("quietHoursStart", "quiet_hours_start", "smallint"),
        ("quietHoursEnd", "quiet_hours_end", "smallint"),
        ("timezone", "timezone", "text"),
        ("maxUnpromptedPerDay", "max_unprompted_per_day", "smallint"),
        ("minMinutesBetween", "min_minutes_between", "smallint"),
        ("listenIn", "listen_in", "boolean"),
    ];
    let mut settings = Map::new();
    let mut sets = vec![];
    for (key, col, ty) in cols {
        if let Some(v) = patch.get(key) {
            settings.insert(key.into(), v.clone());
            sets.push(format!("{col} = (($3::jsonb)->>'{key}')::{ty}"));
        }
    }
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE group_channels g SET {}, updated_at = now()
         WHERE g.id = $1::uuid AND g.owner_user_id = $2::uuid RETURNING {}",
        sets.join(", "),
        group_json()
    )))
    .bind(&id)
    .bind(user)
    .bind(Value::Object(settings.clone()).to_string())
    .fetch_optional(db)
    .await?;
    let Some(group) = one(row)? else {
        return Ok(not_found());
    };
    invalidate_value(&group, false);
    group_audit(
        db,
        user,
        &group,
        json!({ "settings": settings, "byAdmin": false }),
    )
    .await;
    Ok(Reply::ok(json!({ "groupChannel": group })))
}

/// A REST write changed the row: the runtime lookup (and, for a bridge
/// change, its threads) is read again.
fn invalidate_value(group: &Value, threads: bool) {
    let s = |k: &str| group[k].as_str().unwrap_or_default();
    group_store::invalidate(s("channelType"), s("channelId"));
    if threads {
        group_store::forget_threads(s("id"));
    }
}

/// `unbindInTx`: the thread → room rows go, the channel leaves the space,
/// the space's audit trail says who and why.
async fn unbind_in_tx(
    tx: &mut PgConnection,
    group: &Value,
    actor: &str,
    reason: &str,
) -> Result<(), Refusal> {
    let (Some(id), Some(ws)) = (group["id"].as_str(), group["workspaceId"].as_str()) else {
        return Ok(());
    };
    sqlx::query("DELETE FROM group_channel_rooms WHERE group_channel_id = $1::uuid")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE group_channels SET workspace_id = NULL, updated_at = now() WHERE id = $1::uuid",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    spaces::audit(
        tx,
        actor,
        "space_updated",
        ws,
        Some(("group_channel", id)),
        json!({
            "bound": false,
            "reason": reason,
            "channelType": group["channelType"],
            "channelId": group["channelId"],
            "label": group["label"],
        }),
    )
    .await
}

/// `DELETE /api/me/group-channels/{id}`: `removeGroupChannel`, owner only.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let user = match caller(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    // Owner only here, even for an admin (the admin page has its own route).
    match group_store::remove(state.db()?, &id, user, false).await? {
        Some(_) => {}
        None => return Ok(not_found()),
    }
    Ok(Reply::ok(json!({ "deleted": true })))
}

/// The bind body: `{ workspaceId, acknowledged, roomId? }`, no extra keys.
fn bind_body(bytes: &Bytes) -> Result<(String, bool, Option<String>), Failure> {
    let invalid = || Failure::Validation("body".into());
    let b = body_object(bytes)?;
    if b.keys()
        .any(|k| !["workspaceId", "acknowledged", "roomId"].contains(&k.as_str()))
    {
        return Err(invalid());
    }
    let uuid = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .filter(|s| is_uuid(s))
            .map(str::to_owned)
    };
    let ws = uuid(b.get("workspaceId")).ok_or_else(invalid)?;
    let ack = b
        .get("acknowledged")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    let room = match b.get("roomId") {
        None => None,
        v => Some(uuid(v).ok_or_else(invalid)?),
    };
    Ok((ws, ack, room))
}

/// `POST /api/me/group-channels/{id}/bind`: `bindGroupChannel`.
pub(crate) async fn bind(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let (ws, acknowledged, room) = bind_body(&bytes)?;
    let user = match caller(&p) {
        Ok(u) => u.to_owned(),
        Err(r) => return Ok(r),
    };
    let sp = match spaces::Sp::new(&state).await {
        Ok(sp) => sp,
        Err(e) => return done(Err(e)),
    };
    done(bind_in(&sp, &user, &id, &ws, acknowledged, room.as_deref()).await)
}

async fn bind_in(
    sp: &spaces::Sp<'_>,
    user: &str,
    id: &str,
    ws: &str,
    acknowledged: bool,
    room: Option<&str>,
) -> Result<Reply, Refusal> {
    if !acknowledged {
        return refuse(
            "invalid_input",
            "Confirm that everyone in the channel can read what the room shows",
        );
    }
    let mut tx = sp.db.begin().await?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM group_channels g WHERE g.id = $1::uuid AND g.owner_user_id = $2::uuid
         FOR UPDATE LIMIT 1",
        group_json()
    )))
    .bind(id)
    .bind(user)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(group) = one(row)? else {
        return refuse("not_found", "Group channel not found");
    };
    let read = Read {
        lock: Some("SHARE"),
        any_account: false,
    };
    require_can(
        spaces::membership(&mut tx, sp.hosts(), user, ws, read).await?,
        "manage_space",
    )?;
    let archived: Option<bool> = sqlx::query_scalar(
        "SELECT archived_at IS NOT NULL FROM workspaces WHERE id = $1::uuid LIMIT 1",
    )
    .bind(ws)
    .fetch_optional(&mut *tx)
    .await?;
    if archived == Some(true) {
        return refuse("archived", "This space is archived");
    }
    if !group["workspaceId"].is_null() {
        return refuse(
            "invalid_input",
            "This channel is already bound to a space; unbind it first",
        );
    }
    sqlx::query("DELETE FROM group_channel_rooms WHERE group_channel_id = $1::uuid")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if let Some(room) = room {
        bind_room(&mut tx, id, ws, room).await?;
    }
    let updated: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE group_channels g SET workspace_id = $2::uuid, updated_at = now()
         WHERE g.id = $1::uuid RETURNING {}",
        group_json()
    )))
    .bind(id)
    .bind(ws)
    .fetch_optional(&mut *tx)
    .await?;
    let closed: Vec<String> = sqlx::query_scalar(
        "UPDATE sessions SET status = 'completed', updated_at = now()
         WHERE group_channel_id = $1::uuid AND status = 'active' RETURNING id::text",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let mut details = json!({
        "bound": true,
        "acknowledged": BIND_ACKNOWLEDGEMENT,
        "channelType": group["channelType"],
        "channelId": group["channelId"],
        "label": group["label"],
    });
    if let Some(room) = room {
        details["roomId"] = room.into();
    }
    details["closedSessions"] = closed.len().into();
    spaces::audit(
        &mut tx,
        user,
        "space_updated",
        ws,
        Some(("group_channel", id)),
        details,
    )
    .await?;
    tx.commit().await?;
    invalidate_value(&group, true);
    Ok(Reply::ok(json!({ "groupChannel": one(updated)? })))
}

/// `roomId`: an open room of the space, not bound elsewhere, becomes the
/// channel's main thread.
async fn bind_room(tx: &mut PgConnection, id: &str, ws: &str, room: &str) -> Result<(), Refusal> {
    // Locked: making the room private waits for this binding, then refuses.
    let found: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT workspace_id::text, room_visibility::text FROM sessions
         WHERE id = $1::uuid AND kind = 'room' FOR SHARE LIMIT 1",
    )
    .bind(room)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((_, visibility)) = found.filter(|(w, _)| w.as_deref() == Some(ws)) else {
        return refuse("invalid_input", "That room is not in this space");
    };
    if visibility.as_deref() != Some("space") {
        return refuse(
            "invalid_input",
            "Only an open room can be bound: the channel reads it",
        );
    }
    let mapped: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM group_channel_rooms WHERE session_id = $1::uuid LIMIT 1")
            .bind(room)
            .fetch_optional(&mut *tx)
            .await?;
    if mapped.is_some() {
        return refuse("invalid_input", "That room is already bound to a channel");
    }
    sqlx::query(
        "INSERT INTO group_channel_rooms (group_channel_id, thread_id, session_id)
         VALUES ($1::uuid, $2, $3::uuid)",
    )
    .bind(id)
    .bind(MAIN_THREAD)
    .bind(room)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// `DELETE /api/me/group-channels/{id}/bind`: `unbindGroupChannel` (the
/// channel's owner, or an owner of the bound space).
pub(crate) async fn unbind(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    uuid_param(&id)?;
    let user = match caller(&p) {
        Ok(u) => u.to_owned(),
        Err(r) => return Ok(r),
    };
    let sp = match spaces::Sp::new(&state).await {
        Ok(sp) => sp,
        Err(e) => return done(Err(e)),
    };
    done(unbind_in(&sp, &user, &id).await)
}

async fn unbind_in(sp: &spaces::Sp<'_>, user: &str, id: &str) -> Result<Reply, Refusal> {
    let mut tx = sp.db.begin().await?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM group_channels g WHERE g.id = $1::uuid FOR UPDATE LIMIT 1",
        group_json()
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(mut group) = one(row)?.filter(|g| !g["workspaceId"].is_null()) else {
        return refuse("not_found", "Group channel not found");
    };
    let ws = group["workspaceId"].as_str().unwrap_or_default().to_owned();
    let member = spaces::membership(&mut tx, sp.hosts(), user, &ws, Read::default()).await?;
    let space_owner = can(member.as_ref().map(|m| m.role.as_str()), "manage_space");
    if group["ownerUserId"].as_str() != Some(user) && !space_owner {
        return refuse("not_found", "Group channel not found");
    }
    unbind_in_tx(&mut tx, &group, user, "unbound").await?;
    tx.commit().await?;
    invalidate_value(&group, true);
    // `{ ...group, workspaceId: null }`: the row as read, unbound.
    group["workspaceId"] = Value::Null;
    Ok(Reply::ok(json!({ "groupChannel": group })))
}

// ── webhooks ─────────────────────────────────────────────────────────────

fn text(status: u16, body: impl Into<String>) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    crate::pipeline::explicit(
        status,
        (
            [(axum::http::header::CONTENT_TYPE, "text/plain;charset=utf-8")],
            body.into(),
        )
            .into_response(),
    )
}

/// Whether the configured adapter should authenticate this Bot Framework call.
pub(crate) fn accepts_teams_callback(headers: &HeaderMap) -> bool {
    registry::get("teams").is_some()
        && headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|jwt| {
                let mut parts = jwt.split('.');
                (0..3).all(|_| parts.next().is_some_and(|part| !part.is_empty()))
                    && parts.next().is_none()
            })
}

/// `POST /api/channels/teams/webhook`.
pub(crate) async fn teams_webhook(headers: HeaderMap, body: Bytes) -> Response {
    match registry::get("teams") {
        None => {
            tracing::warn!("Teams webhook received but channel not registered");
            text(503, "Service unavailable")
        }
        Some(ch) => ch.webhook(&headers, body).await,
    }
}

/// `GET /api/channels/whatsapp/webhook`: Meta's verification.
pub(crate) async fn whatsapp_verify(RawQuery(query): RawQuery) -> Response {
    match registry::get("whatsapp") {
        None => {
            tracing::warn!("WhatsApp webhook verification attempted but channel not registered");
            text(404, "Channel not configured")
        }
        Some(ch) => {
            let (status, body) = ch.verify(&query_map(query.as_deref()));
            text(status, body)
        }
    }
}

/// `POST /api/channels/whatsapp/webhook`: always 200 to Meta unless the
/// adapter refuses the signature.
pub(crate) async fn whatsapp_webhook(headers: HeaderMap, body: Bytes) -> Response {
    match registry::get("whatsapp") {
        None => {
            tracing::warn!("WhatsApp webhook received but channel not registered");
            text(200, "OK")
        }
        Some(ch) => ch.webhook(&headers, body).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_body_matches_the_route_schema() {
        let ws = "00000000-0000-4000-8000-000000000001";
        let ok = |s: &str| bind_body(&Bytes::from(s.to_owned()));
        assert_eq!(
            ok(&format!(r#"{{"workspaceId":"{ws}","acknowledged":false}}"#)).unwrap(),
            (ws.to_owned(), false, None)
        );
        assert!(
            ok(&format!(
                r#"{{"workspaceId":"{ws}","acknowledged":true,"roomId":"{ws}"}}"#
            ))
            .unwrap()
            .2
            .is_some()
        );
        assert!(ok(&format!(r#"{{"workspaceId":"{ws}"}}"#)).is_err());
        assert!(ok(r#"{"workspaceId":"x","acknowledged":true}"#).is_err());
        assert!(
            ok(&format!(
                r#"{{"workspaceId":"{ws}","acknowledged":true,"roomId":null}}"#
            ))
            .is_err()
        );
        assert!(
            ok(&format!(
                r#"{{"workspaceId":"{ws}","acknowledged":true,"x":1}}"#
            ))
            .is_err()
        );
    }

    #[test]
    fn settings_patch_bounds() {
        let p = |s: &str| {
            settings_patch(
                serde_json::from_str::<Value>(s)
                    .unwrap()
                    .as_object()
                    .unwrap(),
            )
        };
        assert!(p(r#"{"mode":"listen","quietHoursStart":null,"quietHoursEnd":23}"#).is_ok());
        assert!(p(r#"{"mode":"loud"}"#).is_err());
        assert!(p(r#"{"minMinutesBetween":9}"#).is_err());
        assert!(p(r#"{"maxUnpromptedPerDay":1.5}"#).is_err());
        assert!(p(r#"{"ownerUserId":"x"}"#).is_err());
    }

    #[tokio::test]
    async fn webhooks_without_adapters_answer_like_node() {
        let r = teams_webhook(HeaderMap::new(), Bytes::new()).await;
        assert_eq!(r.status(), 503);
        let r = whatsapp_verify(RawQuery(Some("hub.mode=subscribe".into()))).await;
        assert_eq!(r.status(), 404);
        let r = whatsapp_webhook(HeaderMap::new(), Bytes::from_static(b"{}")).await;
        assert_eq!(r.status(), 200);
        let body = axum::body::to_bytes(r.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], b"OK");
    }
}
