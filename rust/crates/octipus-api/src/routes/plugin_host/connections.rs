//! `connections:read` of src/api/routes/plugin-host.ts and
//! src/plugins/packages/host-connections.ts: the refusals, the caller's
//! approved connection profiles, and one masked GET through an approved
//! connection ([`super::credential_connections`]); above level 1 only the
//! connections the plugin's data approval trusts.

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Map, Value, json};

use super::authz::{Authorized, Host, Out, run};
use super::credential_connections::{self as cc, Profile};
use super::tasks::{answer, body_of, invalid};
use super::validate as v;
use crate::pipeline::Failure;

const PERSONAL_ONLY: &str = "Connections require a personal workspace at protection level 1";

/// The package row's `settings` (`{}` when it has none).
async fn settings_of(a: &Authorized) -> Result<Map<String, Value>, Failure> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT settings::text FROM plugin_packages WHERE name = $1 LIMIT 1")
            .bind(&a.grant.plugin)
            .fetch_optional(&a.db)
            .await?;
    Ok(raw
        .and_then(|r| serde_json::from_str::<Value>(&r).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default())
}

/// `connectionGetAllowed`: the exact connection/path pair the admin granted.
fn connection_get_allowed(settings: &Map<String, Value>, connection: &str, path: &str) -> bool {
    let id_ok = (1..=80).contains(&connection.len())
        && connection
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-');
    if !id_ok
        || !path.starts_with('/')
        || path.starts_with("//")
        || path.contains(['\\', '\r', '\n', '\0', '#'])
    {
        return false;
    }
    let Some(Value::String(grants)) = settings.get("connection_grants") else {
        return false;
    };
    // `.length` in UTF-16 units.
    if grants.encode_utf16().count() > 20_000 {
        return false;
    }
    let Ok(Value::Object(grants)) = serde_json::from_str::<Value>(grants) else {
        return false;
    };
    grants
        .get(connection)
        .and_then(Value::as_array)
        .is_some_and(|paths| paths.len() <= 100 && paths.iter().any(|p| p.as_str() == Some(path)))
}

/// `GET /plugin-host/connections`.
pub(crate) async fn connections(h: Host) -> Response {
    let state = std::sync::Arc::clone(&h.state);
    run(
        &h,
        "connections.options",
        Some("connections:read"),
        false,
        |a| async move {
            if a.principal.is_shared() {
                return Ok(answer(
                    StatusCode::FORBIDDEN,
                    json!({ "error": PERSONAL_ONLY, "code": "connection_context" }),
                ));
            }
            let settings = settings_of(&a).await?;
            // `JSON.parse(String(row?.settings.connection_grants ?? '{}'))`.
            let raw = match settings.get("connection_grants") {
                None | Some(Value::Null) => "{}".to_owned(),
                Some(Value::String(s)) => s.clone(),
                // ponytail: a non-string setting is refused like one that does not
                // parse; Node's `String(x)` of an array like ["{}"] would parse.
                Some(_) => String::new(),
            };
            let Ok(Value::Object(grants)) = serde_json::from_str::<Value>(&raw) else {
                return Ok(answer(
                    StatusCode::CONFLICT,
                    json!({ "error": "Review the plugin’s connection access in setup." }),
                ));
            };
            let native = native_of(&state)?;
            let ws = Some(a.principal.workspace_id().to_owned());
            let profiles = cc::available(native, &a.grant.user_id, ws.as_deref()).await?;
            let level = a.grant.read_level();
            let approval = super::super::plugin_host::data_approval(&a.db, &a.grant.plugin).await?;
            let hash = content_hash(&a).await?;
            let approved = approval.as_ref().filter(|ap| {
                hash.is_some() && ap.get("contentHash").and_then(Value::as_str) == hash.as_deref()
            });
            if level > 1
                && approved.is_none_or(|ap| f64::from(level) > ap.get("level").and_then(Value::as_f64).unwrap_or(0.0))
            {
                return Ok(answer(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "Review plugin Data access for this classification.", "code": "connection_context" }),
                ));
            }
            let list: Vec<Value> = profiles
                .iter()
                .filter(|c| {
                    c.http.is_some()
                        && grants.contains_key(&c.id)
                        && (level <= 1 || approved.is_some_and(|ap| trusted(ap, c)))
                })
                .filter_map(|c| {
                    let h = c.http.as_ref()?;
                    Some(json!({ "id": c.id, "origin": h.origin, "pathPrefix": h.path_prefix, "paths": grants.get(&c.id) }))
                })
                .collect();
            Ok(Out::ok(json!({ "connections": list })))
        },
    )
    .await
}

fn native_of(state: &crate::AppState) -> Result<&crate::pipeline::Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("connections without a database"))
}

/// `findRow(plugin).contentHash`.
async fn content_hash(a: &Authorized) -> Result<Option<String>, Failure> {
    Ok(
        sqlx::query_scalar("SELECT content_hash FROM plugin_packages WHERE name = $1 LIMIT 1")
            .bind(&a.grant.plugin)
            .fetch_optional(&a.db)
            .await?
            .flatten(),
    )
}

/// `trustedProtectionConnection(approval, profile)`.
pub(super) fn trusted(approval: &Value, p: &Profile) -> bool {
    let Some(h) = p.http.as_ref() else {
        return false;
    };
    approval
        .get("connections")
        .and_then(Value::as_array)
        .is_some_and(|cs| {
            cs.iter().any(|c| {
                c.get("id").and_then(Value::as_str) == Some(p.id.as_str())
                    && c.get("origin").and_then(Value::as_str) == Some(h.origin.as_str())
                    && c.get("pathPrefix").and_then(Value::as_str) == Some(h.path_prefix.as_str())
            })
        })
}

/// A `pluginConnectionGet` refusal: its status, also in the body.
fn get_refusal(status: u16, error: &str, code: &str) -> Out {
    let mut out = Out::refuse(
        StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN),
        error,
        code,
    );
    out.body["status"] = status.into();
    out
}

/// `POST /plugin-host/connections/get`.
#[allow(clippy::too_many_lines)] // one Node handler with pluginConnectionGet
pub(crate) async fn connections_get(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::connections_get) else {
        return invalid();
    };
    let state = std::sync::Arc::clone(&h.state);
    run(
        &h,
        "connections.get",
        Some("connections:read"),
        false,
        |a| async move {
            if a.principal.is_shared() {
                return Ok(Out::refuse(
                    StatusCode::FORBIDDEN,
                    PERSONAL_ONLY,
                    "connection_context",
                ));
            }
            let settings = settings_of(&a).await?;
            let native = native_of(&state)?;
            let user = a.grant.user_id.clone();
            let ws = a.grant.workspace_id.clone();
            let text = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            let (connection, path) = (text("connection"), text("path"));
            let mut expected_origin = b.get("expectedOrigin").and_then(Value::as_str).map(str::to_owned);
            let level = a.grant.read_level();
            if level > 1 {
                let approval = super::super::plugin_host::data_approval(&a.db, &a.grant.plugin).await?;
                let hash = content_hash(&a).await?;
                let approved = approval.filter(|ap| {
                    hash.is_some()
                        && ap.get("contentHash").and_then(Value::as_str) == hash.as_deref()
                        && f64::from(level) <= ap.get("level").and_then(Value::as_f64).unwrap_or(0.0)
                });
                let Some(approved) = approved else {
                    return Ok(answer(
                        StatusCode::FORBIDDEN,
                        json!({ "error": "Review plugin Data access for this classification.", "code": "connection_context" }),
                    ));
                };
                // Outside `pluginConnectionGet`'s catch: an unknown connection is Node's throw.
                let profile = cc::connection_for(native, &connection, &user, ws.as_deref()).await?;
                let target = approved
                    .get("connections")
                    .and_then(Value::as_array)
                    .and_then(|cs| cs.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(connection.as_str())));
                let pathname = url::Url::parse("http://connection.invalid")
                    .ok()
                    .and_then(|base| base.join(&path).ok())
                    .map(|u| u.path().to_owned())
                    .unwrap_or_default();
                let inside = |t: &Value| {
                    let prefix = t.get("pathPrefix").and_then(Value::as_str).unwrap_or_default();
                    pathname == prefix
                        || pathname.starts_with(&format!("{}/", prefix.strip_suffix('/').unwrap_or(prefix)))
                };
                let Some(target) = target.filter(|t| trusted(&approved, &profile) && inside(t)) else {
                    return Ok(answer(
                        StatusCode::FORBIDDEN,
                        json!({ "error": "This connection is not approved for Internal data. Review plugin Data access.", "code": "connection_trust" }),
                    ));
                };
                expected_origin = Some(target.get("origin").and_then(Value::as_str).unwrap_or_default().to_owned());
            }
            if !connection_get_allowed(&settings, &connection, &path) {
                return Ok(get_refusal(
                    403,
                    "Connection/path is not approved in this plugin’s connection_grants setting",
                    "connection_not_approved",
                ));
            }
            let held = super::user_held_scopes(
                native,
                &user,
                &["connections:read".to_owned()],
                Some(""),
                ws.as_deref(),
            )
            .await?;
            if !held.iter().any(|s| s == "connections:read") {
                return Ok(get_refusal(
                    403,
                    "Connection reads denied by user policy",
                    "connection_denied",
                ));
            }
            let fetched = async {
                let profile = cc::connection_for(native, &connection, &user, ws.as_deref())
                    .await
                    .map_err(|e| e.to_string())?;
                if let Some(origin) = &expected_origin
                    && Some(origin.as_str()) != profile.http.as_ref().map(|h| h.origin.as_str())
                {
                    return Ok(Err(()));
                }
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    cc::get(native, &profile, &user, ws.as_deref(), &path),
                )
                .await
                .map_err(|_| "timed out".to_owned())?
                .map(Ok)
            };
            match fetched.await {
                Ok(Ok(out)) => Ok(Out::ok(out)),
                Ok(Err(())) => Ok(get_refusal(
                    403,
                    "Saved engine URL does not match the approved connection origin",
                    "connection_origin_mismatch",
                )),
                Err(err) => {
                    // The package never learns why (a credential, a configuration, a provider error).
                    tracing::info!(err, plugin = a.grant.plugin, "plugin-host: connections.get failed");
                    Ok(get_refusal(
                        502,
                        "Approved connection request failed; check connection access, TLS and service availability",
                        "connection_failed",
                    ))
                }
            }
        },
    )
    .await
}

#[cfg(test)]
mod unit {
    use serde_json::{Map, Value, json};

    fn settings(grants: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("connection_grants".into(), json!(grants));
        m
    }

    #[test]
    fn connection_get_allowed_needs_the_exact_granted_pair() {
        let s = settings(r#"{"gitlab":["/api/v4/projects","/x"]}"#);
        let ok = super::connection_get_allowed;
        assert!(ok(&s, "gitlab", "/api/v4/projects"));
        assert!(!ok(&s, "gitlab", "/api/v4/projects/1"));
        assert!(!ok(&s, "github", "/x"));
        assert!(!ok(&s, "gitlab", "//x"));
        assert!(!ok(&s, "gitlab", "/x#a"));
        assert!(!ok(&s, "git lab", "/x"));
        assert!(!ok(&settings("[]"), "gitlab", "/x"));
        assert!(!ok(&settings("nope"), "gitlab", "/x"));
        assert!(!ok(&Map::new(), "gitlab", "/x"));
    }
}
