//! `connections:read` of src/api/routes/plugin-host.ts and
//! src/plugins/packages/host-connections.ts: the refusals that need no
//! connection profile (a space, the package's `connection_grants` setting,
//! the user's rules) answer natively.
//!
//! Not native yet (the call fails as Node's `run` answers a throw, owner N1
//! 67921d0e): anything that reads a connection profile
//! (`readAvailableConnectionProfiles`, `connectionFor`, `authenticatedFetch`
//! of src/security/credential-connections.ts: the operator file, vault API
//! connections, login-token sessions, certificate pinning, redaction), and
//! a call above level 1 (the data approval's trusted connections).

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Map, Value, json};

use super::authz::{Authorized, Host, Out, not_native, run};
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
            if !matches!(serde_json::from_str::<Value>(&raw), Ok(Value::Object(_))) {
                return Ok(answer(
                    StatusCode::CONFLICT,
                    json!({ "error": "Review the plugin’s connection access in setup." }),
                ));
            }
            Err(not_native("connections.options (connection profiles)"))
        },
    )
    .await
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
            if a.grant.read_level() > 1 {
                return Err(not_native("connections.get above level 1"));
            }
            let settings = settings_of(&a).await?;
            let text = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default();
            if !connection_get_allowed(&settings, text("connection"), text("path")) {
                return Ok(get_refusal(
                    403,
                    "Connection/path is not approved in this plugin’s connection_grants setting",
                    "connection_not_approved",
                ));
            }
            let native = state
                .native
                .as_ref()
                .ok_or_else(|| Failure::internal("connections without a database"))?;
            let held = super::user_held_scopes(
                native,
                &a.grant.user_id,
                &["connections:read".to_owned()],
                Some(""),
                a.grant.workspace_id.as_deref(),
            )
            .await?;
            if !held.iter().any(|s| s == "connections:read") {
                return Ok(get_refusal(
                    403,
                    "Connection reads denied by user policy",
                    "connection_denied",
                ));
            }
            Err(not_native("connections.get (connection profiles)"))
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
