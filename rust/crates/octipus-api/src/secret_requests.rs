//! `request_secret`: an agent asks its user for a key. The value goes from the
//! web app straight into the vault; the agent only learns that it is there.
//!
//! The wait is an approval ([`crate::approvals`]) of kind `secret`, which only
//! [`provide`] can approve. A key alone is of little use to an agent, so the
//! request may name the API it is for; the user allows that on the same card.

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
    if name.is_empty() || name.len() > 80 || !name.chars().all(plain) {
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
            // The others use a Login or name further vault entries.
            if !matches!(kind, Some("bearer" | "header" | "basic-token"))
                && c.pointer("/auth/username").is_none()
                || c.pointer("/auth/usernameCredential").is_some()
                || c.get("tls").is_some()
            {
                return Err("connection.auth must be bearer, basic-token, header (name, prefix) or basic (username); tls cannot be set here".into());
            }
            Some(vault_connection::parse(c).map_err(|e| format!("connection: {e}"))?)
        }
    };
    Ok((name.to_owned(), reason.to_owned(), replace, connection))
}

/// The user's own entry of that name: `(id, is a Login)`.
async fn existing(
    db: &sqlx::PgPool,
    user: &str,
    name: &str,
) -> Result<Option<(String, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id::text, credential_type = 'login' FROM vault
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
    let known = existing(state.db().map_err(|e| e.to_string())?, user, &name)
        .await
        .map_err(|e| e.to_string())?;
    match known {
        Some((_, true)) => return Err(format!("\"{name}\" is a Login. Use another name.")),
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
    let secret = json!({ "name": name, "reason": reason, "replaces": known.is_some(), "connection": connection });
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
    Ok(usable(&name, connected.as_ref()).to_string())
}

const STORED: &str = "stored";
const CONNECTED: &str = "stored and connected";

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

/// Store `value` as the user's entry `name`, in place when it exists. `None`
/// when the name belongs to a Login.
async fn store(
    state: &Arc<AppState>,
    user: &str,
    name: &str,
    value: &str,
) -> Result<Option<String>, Failure> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let keys = native.vault_keys().await?;
    let row = match existing(&native.db, user, name).await? {
        Some((_, true)) => None,
        Some((id, false)) => {
            let owner = VaultKeyRow {
                scope: "user",
                user_id: user,
                workspace_id: None,
            };
            let sealed = vault::sealed(&keys, owner, value, true)?;
            let lists = [None, None, None];
            let unset = vault::Expiry::Unset;
            vault::update_row(&native.db, user, &id, Some(sealed), None, lists, unset).await?
        }
        None => {
            let to = vault::Owner {
                user,
                scope: "user",
                workspace: None,
            };
            let about = Some("Entered when an agent asked for it");
            let lists = [None, None, None];
            let unset = vault::Expiry::Unset;
            vault::store(
                &native.db, &keys, to, name, value, "api_key", about, lists, unset,
            )
            .await?
        }
    };
    if row.is_some() {
        vault::changed(state, name);
    }
    Ok(row.and_then(|r| r["id"].as_str().map(str::to_owned)))
}

/// `POST /api/chat/approvals/{id}/secret` `{ value, connect }`: the user's
/// answer to a secret request. `connect` allows the API that it names.
pub(crate) async fn provide(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let value = match body.get("value").and_then(Value::as_str).map(str::trim) {
        Some(v) if !v.is_empty() && v.len() <= MAX_VALUE => v,
        _ => return Err(Failure::Validation("body".into())),
    };
    let connect = body.get("connect") == Some(&Value::Bool(true));
    let Some(user) = &principal.user else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    if !has_chat_scope(&principal) {
        return Ok(error(StatusCode::FORBIDDEN, "Missing scope: chat"));
    }
    let Some(secret) = state.approvals.secret(&id, &user.id) else {
        return Ok(error(StatusCode::NOT_FOUND, NOT_FOUND));
    };
    if let Some(native) = &state.native {
        let keys = native.vault_keys().await?;
        let why = crate::secret_refs::refusal(&native.db, &keys, &user.id, value).await;
        if let Some(why) = why {
            return Ok(vault::bad_reference(&why));
        }
    }
    let name = secret["name"].as_str().unwrap_or_default();
    let Some(row) = store(&state, &user.id, name, value).await? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "This name belongs to a Login. Decline, and the agent can ask with another name.",
        ));
    };
    let connection = Some(&secret["connection"]).filter(|c| connect && !c.is_null());
    if connection.is_some()
        && let Some(native) = &state.native
        && let Err(e) =
            vault_connection::save(native, &user.id, &row, None, connection, user.is_admin).await
    {
        let (status, why) = e.answer();
        let why = format!("The secret is stored, but the API could not be allowed: {why}");
        return Ok(error(status, &why));
    }
    let how = connection.map_or(STORED, |_| CONNECTED);
    let settled = state.approvals.provided(&state, &id, &user.id, how).await?;
    Ok(match settled {
        Decision::Resolved(_) => Reply::ok(json!({ "success": true })),
        Decision::Refused(why) => error(
            StatusCode::CONFLICT,
            &format!("The secret is stored. {why}"),
        ),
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
        ] {
            assert!(with(auth.clone()).is_ok_and(|r| r.3.is_some()), "{auth}");
        }
        // These would send another entry of the vault along.
        for auth in [
            json!({ "type": "basic", "usernameCredential": "other" }),
            json!({ "type": "header-template", "name": "X", "template": "<a><other>" }),
            json!({ "type": "login" }),
        ] {
            assert!(with(auth.clone()).is_err(), "{auth}");
        }
    }
}
