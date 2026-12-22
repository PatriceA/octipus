//! `/api/heartbeat/me` (src/api/routes/heartbeat.ts): the caller's own
//! heartbeat preferences over their plain heartbeat hook
//! (`getHeartbeatPrefs` / `setHeartbeatPrefs`, src/core/heartbeat.ts), the
//! server-wide `heartbeat.*` settings read-only, the connected mailbox and
//! what agents recently did with their mail.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::{body_object, rows};
use super::sessions::has_scope;
use super::settings::ctx;
use crate::AppState;
use crate::oauth::OAuthManager;
use crate::pipeline::{Failure, Principal, Reply};

const HOOK_INTERVAL_MIN: i64 = 5;
const HOOK_INTERVAL_MAX: i64 = 1440;
const SERVER_KEYS: [&str; 7] = [
    "enabled",
    "intervalMinutes",
    "quietHoursStart",
    "quietHoursEnd",
    "quietHoursTimezone",
    "maxRunsPerDay",
    "probeEmail",
];
/// The plain (not role) heartbeat hooks of `$1`.
const PLAIN: &str =
    "trigger = 'heartbeat' AND user_id::text = $1 AND trigger_config->>'role' IS NULL";

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

/// `plainHeartbeatHook`: `(id, isEnabled, triggerConfig)`.
async fn plain_hook(db: &PgPool, uid: &str) -> Result<Option<(String, bool, Value)>, Failure> {
    let row: Option<(String, bool, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id::text, is_enabled, coalesce(trigger_config, '{{}}'::jsonb)::text FROM hooks
         WHERE {PLAIN} ORDER BY is_enabled DESC, created_at ASC LIMIT 1"
    )))
    .bind(uid)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(id, on, cfg)| (id, on, serde_json::from_str(&cfg).unwrap_or(json!({})))))
}

/// `hookIntervalMinutes(hook, { intervalMinutes: 0 })`.
#[allow(clippy::cast_possible_truncation)]
fn own_interval(cfg: &Value) -> Option<i64> {
    cfg["intervalMinutes"]
        .as_f64()
        .filter(|n| n.fract() == 0.0)
        .map(|n| n as i64)
        .filter(|n| (HOOK_INTERVAL_MIN..=HOOK_INTERVAL_MAX).contains(n))
}

/// `getHeartbeatPrefs`.
async fn prefs(db: &PgPool, uid: &str) -> Result<Value, Failure> {
    let hook = plain_hook(db, uid).await?;
    let cfg = hook.as_ref().map_or(json!({}), |h| h.2.clone());
    Ok(json!({
        "enabled": hook.as_ref().is_some_and(|h| h.1),
        "intervalMinutes": own_interval(&cfg),
        "watchEmail": cfg["watchEmail"] == true,
        "watchEmailSince": cfg["watchEmailSince"].as_str(),
    }))
}

/// `GET /api/heartbeat/me`.
pub(crate) async fn get_me(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let c = ctx(&state).await?;
    let mut server = Map::new();
    for k in SERVER_KEYS {
        server.insert(k.into(), c.get(&format!("heartbeat.{k}")).await?);
    }
    let db = c.db;
    let mut out = prefs(db, &user.id).await?;
    // `detectProvider(...).catch(() => null)`.
    let mailbox = match c.native.vault_keys().await {
        Ok(keys) => {
            let mgr = OAuthManager::new(db.clone(), keys);
            let mut found = Value::Null;
            for prov in ["google", "microsoft"] {
                match mgr.valid_token_for(&user.id, prov, None).await {
                    Ok(Some(_)) => {
                        found = json!(prov);
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
            found
        }
        Err(_) => Value::Null,
    };
    let outcomes: Vec<String> = sqlx::query_scalar(
        "SELECT json_build_object('provider', provider, 'messageId', message_id, 'outcome', outcome,
           'note', note, 'taskId', task_id,
           'handledAt', to_char(handled_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text
         FROM email_handled WHERE user_id::text = $1 AND status = 'handled'
         ORDER BY handled_at DESC LIMIT 10",
    )
    .bind(&user.id)
    .fetch_all(db)
    .await?;
    // `findStandingNote(...).then(body?.trim()).catch(() => false)`.
    let standing: bool = sqlx::query_scalar::<_, Option<String>>(
        "SELECT n.body FROM notes n
         WHERE n.user_id::text = $1 AND n.slug = 'heartbeat' AND n.archived_at IS NULL
           AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces w WHERE w.id = n.workspace_id AND w.kind = 'personal'))
         ORDER BY n.workspace_id IS NULL DESC, n.pinned DESC, n.updated_at DESC LIMIT 1",
    )
    .bind(&user.id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
    .is_some_and(|b| !octipus_models::js::trim(&b).is_empty());
    out["server"] = Value::Object(server);
    out["mailbox"] = mailbox;
    out["standingInstructions"] = json!(standing);
    out["recentEmail"] = Value::Array(rows(&outcomes)?);
    Ok(Reply::ok(out))
}

/// The `PUT` body: `enabled?`, `intervalMinutes?` (number or null), `watchEmail?`.
#[derive(Debug, PartialEq)]
enum Interval {
    Absent,
    Null,
    Set(f64),
}

struct Patch {
    enabled: Option<bool>,
    interval: Interval,
    watch_email: Option<bool>,
}

fn patch_body(bytes: &Bytes) -> Result<Patch, Failure> {
    let b = body_object(bytes)?;
    let bad = || Failure::Validation("body".into());
    let opt_bool = |k: &str| match b.get(k) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(bad()),
    };
    let interval = match b.get("intervalMinutes") {
        None => Interval::Absent,
        Some(Value::Null) => Interval::Null,
        Some(Value::Number(n)) => Interval::Set(n.as_f64().unwrap_or(f64::NAN)),
        Some(_) => return Err(bad()),
    };
    Ok(Patch {
        enabled: opt_bool("enabled")?,
        interval,
        watch_email: opt_bool("watchEmail")?,
    })
}

/// `ensureHeartbeatHook`: the id.
async fn ensure_hook(db: &PgPool, uid: &str) -> Result<String, Failure> {
    let existing: Option<(String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id::text, is_enabled FROM hooks WHERE {PLAIN} LIMIT 1"
    )))
    .bind(uid)
    .fetch_optional(db)
    .await?;
    if let Some((id, on)) = existing {
        if !on {
            sqlx::query("UPDATE hooks SET is_enabled = true, next_run_at = now(), updated_at = now() WHERE id = $1::uuid")
                .bind(&id)
                .execute(db)
                .await?;
        }
        return Ok(id);
    }
    Ok(sqlx::query_scalar(
        "INSERT INTO hooks (user_id, name, description, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         VALUES ($1::uuid, 'Heartbeat', 'Periodic check-in that reviews standing context and acts or stays silent.',
                 'heartbeat', '{}'::jsonb, 'spawn_agent', '{\"agentPrompt\":\"\"}'::jsonb, true, now())
         RETURNING id::text",
    )
    .bind(uid)
    .fetch_one(db)
    .await?)
}

/// `disableHeartbeatHook`.
async fn disable_hook(db: &PgPool, uid: &str) -> Result<(), Failure> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE hooks SET is_enabled = false, updated_at = now() WHERE {PLAIN}"
    )))
    .bind(uid)
    .execute(db)
    .await?;
    Ok(())
}

/// `setHeartbeatPrefs`: `Ok(Err(message))` is its `RangeError`.
async fn set_prefs(
    db: &PgPool,
    uid: &str,
    patch: &Patch,
) -> Result<Result<Value, String>, Failure> {
    if let Interval::Set(n) = patch.interval {
        #[allow(clippy::cast_precision_loss)]
        let (lo, hi) = (HOOK_INTERVAL_MIN as f64, HOOK_INTERVAL_MAX as f64);
        if n.fract() != 0.0 || n < lo || n > hi {
            return Ok(Err(format!(
                "intervalMinutes must be a whole number from {HOOK_INTERVAL_MIN} to {HOOK_INTERVAL_MAX}"
            )));
        }
    }
    match patch.enabled {
        Some(true) => {
            ensure_hook(db, uid).await?;
        }
        Some(false) => disable_hook(db, uid).await?,
        None => {}
    }
    let mut set = Map::new();
    let drop = patch.interval == Interval::Null;
    if let Interval::Set(n) = patch.interval {
        set.insert("intervalMinutes".into(), octipus_models::js::number(n));
    }
    if let Some(w) = patch.watch_email {
        let current = prefs(db, uid).await?;
        set.insert("watchEmail".into(), json!(w));
        if w && current["watchEmail"] != true {
            set.insert(
                "watchEmailSince".into(),
                json!(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
            );
        }
    }
    if !set.is_empty() || drop {
        let id = if let Some(h) = plain_hook(db, uid).await? {
            h.0
        } else {
            let id = ensure_hook(db, uid).await?;
            disable_hook(db, uid).await?;
            match plain_hook(db, uid).await? {
                Some(h) if h.0 == id => id,
                _ => return Err(Failure::internal("heartbeat hook could not be created")),
            }
        };
        sqlx::query(
            "UPDATE hooks SET trigger_config = CASE WHEN $3 THEN (trigger_config || $2::jsonb) - 'intervalMinutes'
               ELSE trigger_config || $2::jsonb END, updated_at = now() WHERE id = $1::uuid",
        )
        .bind(&id)
        .bind(Value::Object(set).to_string())
        .bind(drop)
        .execute(db)
        .await?;
    }
    Ok(Ok(prefs(db, uid).await?))
}

/// `PUT /api/heartbeat/me`.
pub(crate) async fn put_me(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let patch = patch_body(&bytes)?;
    let Some(user) = p.user.as_ref() else {
        return Ok(unauthenticated());
    };
    if !has_scope(&p, "write") {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Write scope required to change heartbeat settings" }),
        ));
    }
    let c = ctx(&state).await?;
    let failed = || {
        Reply::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "Could not update the heartbeat" }),
        )
    };
    let out = match set_prefs(c.db, &user.id, &patch).await {
        Ok(Ok(v)) => v,
        Ok(Err(range)) => {
            return Ok(Reply::status(
                StatusCode::BAD_REQUEST,
                json!({ "error": range }),
            ));
        }
        Err(err) => {
            tracing::error!(?err, user_id = %user.id, "heartbeat: preferences update failed");
            return Ok(failed());
        }
    };
    // `activateHeartbeatService`: an admin's enable turns the server switch on.
    if patch.enabled == Some(true)
        && user.is_admin
        && has_scope(&p, "admin")
        && c.get("heartbeat.enabled").await? != true
        && let Err(e) = c.set("heartbeat.enabled", json!(true), &user.id).await?
    {
        tracing::error!(error = %e, user_id = %user.id, "heartbeat: preferences update failed");
        return Ok(failed());
    }
    Ok(Reply::ok(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_and_body_follow_node() {
        assert_eq!(own_interval(&json!({"intervalMinutes": 5})), Some(5));
        assert_eq!(own_interval(&json!({"intervalMinutes": 4})), None);
        assert_eq!(own_interval(&json!({"intervalMinutes": 7.5})), None);
        assert_eq!(own_interval(&json!({"intervalMinutes": "10"})), None);
        let b = |s: &str| patch_body(&Bytes::from(s.to_owned()));
        assert!(b(r#"{"enabled":"yes"}"#).is_err());
        assert!(b(r#"{"intervalMinutes":"5"}"#).is_err());
        assert!(b("[]").is_err());
        let p = b(r#"{"intervalMinutes":null,"watchEmail":true}"#).unwrap();
        assert_eq!(p.interval, Interval::Null);
        assert_eq!(p.watch_email, Some(true));
    }
}
