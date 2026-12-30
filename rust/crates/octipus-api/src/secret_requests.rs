//! `request_secret`: an agent asks its user for a key or login. The value goes from the
//! web app straight into the vault; the agent only learns that it is there.
//!
//! The wait is an approval ([`crate::approvals`]) of kind `secret`, which only
//! [`provide`] can approve. A key alone is of little use to an agent, so the
//! request may name the API it is for; the user allows that in the same dialog.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::{Extension, http::StatusCode};
use octipus_security::vault::VaultKeyRow;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::AppState;
use crate::approvals::{Ask, Decision, NOT_FOUND};
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::sessions::{body_object, has_chat_scope};
use crate::routes::{vault, vault_connection};

pub(crate) const TOOL: &str = "request_secret";
const MAX_VALUE: usize = 20_000;

/// The arguments: the entry's name, the reason, whether an existing entry is
/// replaced, and the validated connection.
fn parse(args: &Map<String, Value>) -> Result<(String, String, bool, Option<Value>), String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim);
    let name = text("name").unwrap_or_default();
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    if vault::reserved(name) || name.is_empty() || name.len() > 80 || !name.chars().all(plain) {
        return Err("name must have 1 to 80 letters, digits, dots, dashes or underscores".into());
    }
    let reason = text("reason")
        .filter(|r| !r.is_empty())
        .ok_or("reason must say what the secret is for and where to find it")?;
    let replace = args.get("replace") == Some(&Value::Bool(true));
    let connection = match args.get("connection").filter(|c| !c.is_null()) {
        None => None,
        Some(c) => {
            let kind = c.pointer("/auth/type").and_then(Value::as_str);
            if !matches!(
                kind,
                Some("bearer" | "header" | "basic-token" | "basic" | "login" | "login-token")
            ) || c.pointer("/auth/usernameCredential").is_some()
                || c.get("tls").is_some()
                || c.get("headers").is_some()
                || c.get("allowInsecureHttp") == Some(&Value::Bool(true))
                || !c["origin"]
                    .as_str()
                    .is_some_and(|o| o.starts_with("https://"))
            {
                return Err("Use an HTTPS connection with bearer, header, basic-token, basic (public username), login or login-token authentication and no additional credentials, headers or TLS overrides".into());
            }
            Some(vault_connection::parse(c).map_err(|e| format!("connection: {e}"))?)
        }
    };
    Ok((name.to_owned(), reason.to_owned(), replace, connection))
}

/// A website Login has just an origin. An API Login uses the validated API origin.
fn login_origin(
    args: &Map<String, Value>,
    connection: Option<&Value>,
) -> Result<Option<String>, String> {
    if let Some(origin) = args.get("loginOrigin").filter(|v| !v.is_null()) {
        let raw = origin.as_str().unwrap_or_default();
        if connection.is_some()
            || !raw.starts_with("https://")
            || vault::login_domain(raw).as_deref() != Some(raw)
        {
            return Err(
                "Use loginOrigin only for a website Login, with an HTTPS origin without a path"
                    .into(),
            );
        }
        return Ok(Some(raw.to_owned()));
    }
    Ok(connection
        .filter(|c| matches!(c["auth"]["type"].as_str(), Some("login" | "login-token")))
        .and_then(|c| c["origin"].as_str())
        .map(str::to_owned))
}

/// Capture the exact entry reviewed so an outstanding request cannot overwrite a later edit.
async fn existing(
    db: &sqlx::PgPool,
    user: &str,
    name: &str,
) -> Result<Option<(String, bool, String, Option<String>, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id::text, credential_type = 'login', updated_at::text, (metadata->'apiConnection')::text,
                coalesce(expires_at <= clock_timestamp(),false) FROM vault
         WHERE user_id = $1 AND scope = 'user' AND is_active AND name = $2 LIMIT 1",
    )
    .bind(user)
    .bind(name)
    .fetch_optional(db)
    .await
}

fn usable(name: &str, connection: Option<&Value>) -> Value {
    let how = connection.map_or_else(
        || "Name the entry where a tool asks for a vault entry. connections__list shows whether an API connection uses it; the user adds one under Secrets, Connect API.".to_owned(),
        |c| {
            let id = c["id"].as_str().unwrap_or_default();
            format!("Use connections__request with the connection \"{id}\".")
        },
    );
    json!({ "stored": true, "name": name, "next": how })
}

/// Ask `user` for a secret and wait for it. The answer never has the value.
pub(crate) async fn request(
    state: &Arc<AppState>,
    [user, session, agent]: [&str; 3],
    args: &Map<String, Value>,
    cancel: CancellationToken,
) -> Result<String, String> {
    let (name, reason, replace, connection) = parse(args)?;
    let origin = login_origin(args, connection.as_ref())?;
    let known = existing(state.db().map_err(|e| e.to_string())?, user, &name)
        .await
        .map_err(|e| e.to_string())?;
    match &known {
        Some((_, true, ..)) => return Err(format!("\"{name}\" is a Login. Use another name.")),
        Some(_) if origin.is_some() => return Err("Use a new name for a Login.".into()),
        Some((_, _, _, _, true)) => {
            return Err(format!(
                "Renew the expired entry \"{name}\" in Secrets or use a new name."
            ));
        }
        Some(_) if !replace => {
            return Err(format!(
                "There is already a secret \"{name}\". Use it, or set replace if the service refuses it."
            ));
        }
        _ => {}
    }
    let summary = format!("An agent asks for a secret: {name}");
    // Also shown where the value cannot be entered: chats, phones, terminal.
    let question = format!("{reason}\n\nEnter it in the Octipus web app, never in a chat.");
    let mut secret = json!({ "name": name, "reason": reason, "replaces": known.is_some(), "connection": connection, "loginOrigin": origin });
    if let Some((id, _, revision, previous, _)) = known {
        secret["replaceId"] = json!(id);
        secret["revision"] = json!(revision);
        if let Some(previous) = previous {
            let config: Value = serde_json::from_str(&previous)
                .map_err(|_| "Review the existing API in Secrets")?;
            secret["existingOrigin"] = config["origin"].clone();
        }
    }
    let ask = Ask {
        user,
        session,
        agent,
        summary: &summary,
        question: &question,
        options: None,
        kind: "secret",
    };
    let answer = state
        .approvals
        .ask_secret(state, ask, secret, Duration::from_hours(1), cancel)
        .await
        .map_err(|e| e.to_string())?;
    if answer["approved"] != true {
        let why = answer["reason"].as_str().unwrap_or("denied");
        return Ok(json!({ "stored": false, "name": name, "reason": why }).to_string());
    }
    let connected = connection.filter(|_| answer["response"] == CONNECTED);
    if connected.is_none() && origin.is_some() {
        return Ok(json!({"stored":true,"name":name,"next":"Login saved for its exact website. No API connection was approved. Use browser__fill_login only for an authorized website sign-in."}).to_string());
    }
    Ok(usable(&name, connected.as_ref()).to_string())
}

const STORED: &str = "stored";
const CONNECTED: &str = "stored and connected";

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

/// Only the owner supplies the private fields. The draft determines the entry
/// type, destination and permissions, even if a client submits extra fields.
fn private_fields(body: &Map<String, Value>, secret: &Value) -> Result<(String, Value), Failure> {
    let invalid = || Failure::Validation("body".into());
    let field = |key: &str| body.get(key).and_then(Value::as_str);
    if let Some(origin) = secret["loginOrigin"].as_str() {
        let username = field("username")
            .filter(|s| !s.trim().is_empty() && s.encode_utf16().count() <= 2000)
            .ok_or_else(invalid)?;
        let password = field("password")
            .filter(|s| !s.is_empty() && s.encode_utf16().count() <= MAX_VALUE)
            .ok_or_else(invalid)?;
        let bundle = vault::login_bundle(origin, username, password, false);
        Ok((
            bundle,
            json!({"login":{"origin":origin,"allowInsecureHttp":false}}),
        ))
    } else {
        let value = field("value")
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= MAX_VALUE)
            .ok_or_else(invalid)?;
        Ok((value.to_owned(), json!({})))
    }
}

/// Keep the entry, its API scope and the approval in a single transaction.
/// A duplicate submission, cancellation or failed connection rolls it all back.
async fn store(
    tx: &mut sqlx::PgConnection,
    user: &str,
    secret: &Value,
    ct: octipus_security::vault::VaultCiphertext,
    metadata: &Value,
) -> Result<Option<String>, Failure> {
    let name = secret["name"].as_str().unwrap_or_default();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("vault-login:{user}:user::{name}"))
        .execute(&mut *tx)
        .await?;
    if let Some(id) = secret["replaceId"].as_str() {
        // Match the lock order of manual API edits before updating this row.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(format!("vault-api-secret:{user}:{id}"))
            .execute(&mut *tx)
            .await?;
        return Ok(sqlx::query_scalar(
            "UPDATE vault SET encrypted_value=$1,encryption_iv=$2,encryption_auth_tag=$3,key_version=$4,updated_at=now()
             WHERE user_id=$5 AND name=$6 AND scope='user' AND is_active AND credential_type <> 'login'
             AND (expires_at IS NULL OR expires_at > clock_timestamp())
             AND id=$7::uuid AND updated_at::text=$8 RETURNING id::text"
        ).bind(ct.encrypted_value).bind(ct.encryption_iv).bind(ct.encryption_auth_tag).bind(ct.key_version)
        .bind(user).bind(name).bind(id).bind(secret["revision"].as_str()).fetch_optional(tx).await?);
    }
    let kind = if secret["loginOrigin"].is_string() {
        "login"
    } else {
        "api_key"
    };
    Ok(sqlx::query_scalar(
        "INSERT INTO vault (user_id,scope,name,credential_type,encrypted_value,encryption_iv,encryption_auth_tag,key_version,
            description,metadata,tags,allowed_skills,allowed_agents)
         SELECT $1,'user',$2,$3::credential_type,$4,$5,$6,$7,'Added from a session', $8::jsonb,'{}','{}','{}'
         WHERE NOT EXISTS (SELECT 1 FROM vault WHERE user_id=$1 AND scope='user' AND is_active AND name=$2)
         RETURNING id::text"
    ).bind(user).bind(name).bind(kind).bind(ct.encrypted_value).bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag).bind(ct.key_version).bind(metadata.to_string()).fetch_optional(tx).await?)
}

/// POST /api/chat/approvals/{id}/secret. No credentials in the gateway reply.
pub(crate) async fn provide(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let Some(user) = &principal.user else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    if !has_chat_scope(&principal) {
        return Ok(error(StatusCode::FORBIDDEN, "Missing scope: chat"));
    }
    let Some(secret) = state.approvals.secret(&id, &user.id) else {
        return Ok(error(StatusCode::NOT_FOUND, NOT_FOUND));
    };
    let body = body_object(&bytes)?;
    let (value, metadata) = private_fields(&body, &secret)?;
    let connect = body.get("connect") == Some(&Value::Bool(true));
    let connection = Some(&secret["connection"]).filter(|c| connect && !c.is_null());
    if connection.is_some_and(|c| c["auth"]["type"] == "login")
        && body["username"].as_str().is_some_and(|s| s.contains(':'))
    {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "HTTP Basic usernames cannot contain a colon. Correct the username or choose Only save.",
        ));
    }
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let keys = native.vault_keys().await?;
    let login = secret["loginOrigin"].is_string();
    if !login
        && let Some(why) = crate::secret_refs::refusal(&native.db, &keys, &user.id, &value).await
    {
        return Ok(vault::bad_reference(&why));
    }
    if connection.is_some()
        && let Err(e) = vault_connection::check_profile(native, &user.id, connection).await
    {
        let (status, why) = e.answer();
        return Ok(error(status, why));
    }
    let owner = VaultKeyRow {
        scope: "user",
        user_id: &user.id,
        workspace_id: None,
    };
    let ct = vault::sealed(&keys, owner, &value, !login)?;
    let mut tx = native.db.begin().await?;
    let Some(row) = store(&mut tx, &user.id, &secret, ct, &metadata).await? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "This vault entry changed. Decline and ask for a new draft.",
        ));
    };
    let mut details = json!({"name":secret["name"], "scope":"user","credentialType":if login {"login"} else {"api_key"}});
    if connection.is_some() {
        match vault_connection::save_in(&mut tx, &user.id, &row, None, connection, user.is_admin)
            .await
        {
            Ok(info) => details["connection"] = info,
            Err(e) => {
                let (status, why) = e.answer();
                return Ok(error(status, &format!("Nothing was saved. {why}")));
            }
        }
    }
    sqlx::query(
        "INSERT INTO audit_log (user_id,action,resource_type,resource_id,details)
        VALUES ($1,$2::audit_action,'credential',$3,$4::jsonb)",
    )
    .bind(&user.id)
    .bind(if secret["replaces"] == true {
        "credential_updated"
    } else {
        "credential_created"
    })
    .bind(&row)
    .bind(details.to_string())
    .execute(&mut *tx)
    .await?;
    let how = connection.map_or(STORED, |_| CONNECTED);
    let settled = state
        .approvals
        .provided(&state, &id, &user.id, how, tx)
        .await?;
    Ok(match settled {
        Decision::Resolved(_) => {
            vault::changed(&state, secret["name"].as_str().unwrap_or_default());
            Reply::ok(json!({ "success": true }))
        }
        Decision::Refused(why) => error(StatusCode::CONFLICT, &why),
        Decision::Missing | Decision::Settled => error(StatusCode::NOT_FOUND, NOT_FOUND),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &Value) -> Result<(String, String, bool, Option<Value>), String> {
        parse(args.as_object().expect("object"))
    }

    #[test]
    fn a_request_names_an_entry_and_at_most_one_simple_connection() {
        let ok = read(&json!({ "name": " weather-key ", "reason": "For the forecast" }));
        assert_eq!(
            ok.expect("valid"),
            ("weather-key".into(), "For the forecast".into(), false, None)
        );
        assert!(read(&json!({ "name": "a b", "reason": "x" })).is_err());
        assert!(read(&json!({ "name": "{{secret:x}}", "reason": "x" })).is_err());
        assert!(read(&json!({ "name": "a", "reason": " " })).is_err());
        let with = |auth: Value| {
            read(&json!({ "name": "a", "reason": "x", "connection": {
                "id": "weather", "origin": "https://api.example.com", "pathPrefix": "/v1",
                "auth": auth, "methods": ["GET"] } }))
        };
        for auth in [
            json!({ "type": "bearer" }),
            json!({ "type": "basic-token" }),
            json!({ "type": "header", "name": "X-Key" }),
            json!({ "type": "basic", "username": "me" }),
            json!({"type":"login"}),
            json!({"type":"login-token","loginPath":"/v1/signin"}),
        ] {
            assert!(with(auth.clone()).is_ok_and(|r| r.3.is_some()), "{auth}");
        }
        // These would send another entry of the vault along.
        for auth in [
            json!({ "type": "basic", "usernameCredential": "other" }),
            json!({ "type": "header-template", "name": "X", "template": "<a><other>" }),
            json!({ "type": "login","username":"not-for-the-agent" }),
        ] {
            assert!(with(auth.clone()).is_err(), "{auth}");
        }
    }
}
