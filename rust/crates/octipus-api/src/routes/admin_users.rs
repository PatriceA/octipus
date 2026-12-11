//! Dark admin user management (src/api/routes/admin.ts, `/admin/users`):
//! list, create and edit the install's own accounts. Served only when
//! `OCTIPUS_RUST_DARK_GROUPS` names `admin` (plan item 3j-3b-8g; the joint
//! cutover c9764a53 flips it). `native-routes.json` does not list it, so
//! without the switch Node keeps answering.
//!
//! `isActive` goes through [`super::admin_lifecycle::set_user_active`] (the
//! one writer of `users.is_active`); an `isAdmin` change reconnects the
//! user's gateway sockets (`onUserChanged`, 4004). Node's `forgetInstallAccess`
//! has nothing to forget here: `mayUseInstallModels` is uncached in Rust.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_security::password::hash_password;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::admin_lifecycle::{Outcome, on_user_changed, set_user_active};
use super::notes::{body_object, rows, utf16_len};
use super::scim::local_username_error;
use super::spaces::iso;
use crate::AppState;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};

/// `publicUser(u)` as one JSON text, from the `users` row aliased `u`.
fn public_user_json() -> String {
    format!(
        "json_build_object('id', u.id, 'username', u.username, 'email', u.email,
           'isAdmin', u.is_admin, 'isActive', u.is_active, 'installModels', u.install_models,
           'totpEnabled', u.totp_enabled, 'createdAt', {}, 'updatedAt', {},
           'lastLoginAt', {})::text",
        iso("u.created_at"),
        iso("u.updated_at"),
        iso("u.last_login_at"),
    )
}

fn one(text: String) -> Result<Value, Failure> {
    Ok(rows(&[text])?.pop().unwrap_or(Value::Null))
}

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

// ── body schemas (Elysia `t.Object`, checked before the handler) ────────

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn opt_bool(b: &Map<String, Value>, key: &str) -> Result<Option<bool>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(invalid()),
    }
}

/// An optional `t.String({ minLength })`.
fn opt_string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if utf16_len(s) >= min => Ok(Some(s)),
        Some(_) => Err(invalid()),
    }
}

/// The optional members both bodies share.
struct Edit<'a> {
    email: Option<&'a str>,
    password: Option<&'a str>,
    is_admin: Option<bool>,
    is_active: Option<bool>,
    install_models: Option<bool>,
}

fn edit(b: &Map<String, Value>) -> Result<Edit<'_>, Failure> {
    Ok(Edit {
        email: opt_string(b, "email", 0)?,
        password: opt_string(b, "password", 8)?,
        is_admin: opt_bool(b, "isAdmin")?,
        is_active: opt_bool(b, "isActive")?,
        install_models: opt_bool(b, "installModels")?,
    })
}

/// `hashPassword`, when a (non-empty) password was given. The hash is
/// CPU-bound, so it runs on the blocking pool, not on a Tokio worker.
async fn password_hash(password: Option<&str>) -> Result<Option<String>, Failure> {
    let Some(password) = password.filter(|p| !p.is_empty()).map(str::to_owned) else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|e| Failure::internal(e.to_string()))?
        .map(Some)
        .map_err(|e| Failure::internal(e.to_string()))
}

async fn log(
    db: &PgPool,
    actor: &str,
    action: &str,
    target: &str,
    details: &Value,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, $2::audit_action, 'user', $3, $4::jsonb)",
    )
    .bind(actor)
    .bind(action)
    .bind(target)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

// ── GET /api/admin/users ─────────────────────────────────────────────────

/// `userRepository.listLocal()`: remote members (S7) are not listed. No
/// `ORDER BY`, as in Node.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&principal) {
        return Ok(Reply::status(status, body));
    }
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM users u WHERE u.kind = 'local'",
        public_user_json()
    )))
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "users": rows(&texts)? })))
}

// ── POST /api/admin/users ────────────────────────────────────────────────

pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let username = match body.get("username") {
        Some(Value::String(s)) if (1..=64).contains(&utf16_len(s)) => s.as_str(),
        _ => return Err(invalid()),
    };
    let e = edit(&body)?;
    if let Some((status, body)) = admin_denied(&principal) {
        return Ok(Reply::status(status, body));
    }
    let admin = principal.user.as_ref().map_or("", |u| u.id.as_str());
    if let Some(message) = local_username_error(username) {
        return Ok(error(StatusCode::BAD_REQUEST, message));
    }
    let db = state.db()?;
    let hash = password_hash(e.password).await?;
    // A duplicate username is the unique index's error: Node's 500 too.
    let user = one(sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO users AS u (username, email, password_hash, is_admin, is_active, deactivated_by, install_models)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {}",
        public_user_json()
    )))
    .bind(username)
    .bind(e.email)
    .bind(hash)
    .bind(e.is_admin.unwrap_or(false))
    .bind(e.is_active.unwrap_or(true))
    .bind((e.is_active == Some(false)).then_some("admin"))
    .bind(e.install_models.unwrap_or(true))
    .fetch_one(db)
    .await?)?;
    log(
        db,
        admin,
        "user_created",
        user["id"].as_str().unwrap_or_default(),
        &json!({ "username": user["username"], "isAdmin": user["isAdmin"], "byAdmin": admin }),
    )
    .await?;
    Ok(Reply::ok(user))
}

// ── PATCH /api/admin/users/{id} ──────────────────────────────────────────

pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let e = edit(&body)?;
    if let Some((status, body)) = admin_denied(&principal) {
        return Ok(Reply::status(status, body));
    }
    let admin = principal.user.as_ref().map_or("", |u| u.id.as_str());
    // No admin locks themselves out.
    if id == admin && (e.is_admin == Some(false) || e.is_active == Some(false)) {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "You cannot demote or disable yourself. Use a different admin account.",
        ));
    }
    let db = state.db()?;
    // A non-uuid id is the cast's error, Node's 500 too.
    let before: Option<(bool, String)> =
        sqlx::query_as("SELECT is_admin, kind::text FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(&id)
            .fetch_optional(db)
            .await?;
    let Some((was_admin, _)) = before.filter(|(_, kind)| kind != "remote") else {
        return Ok(error(StatusCode::NOT_FOUND, "User not found"));
    };
    let hash = password_hash(e.password).await?;
    // `Object.keys(updates)`, in the handler's order.
    let mut changes: Vec<&str> = [
        ("email", e.email.is_some()),
        ("isAdmin", e.is_admin.is_some()),
        ("installModels", e.install_models.is_some()),
        ("passwordHash", hash.is_some()),
    ]
    .into_iter()
    .filter_map(|(k, set)| set.then_some(k))
    .collect();
    let has_updates = !changes.is_empty();

    let mut warnings: Vec<String> = vec![];
    if let Some(active) = e.is_active {
        match set_user_active(&state, db, &id, active, Some(admin), "admin").await? {
            Outcome::NotFound => return Ok(error(StatusCode::NOT_FOUND, "User not found")),
            Outcome::Changed { failed } => warnings.extend(
                failed
                    .into_iter()
                    .map(|step| format!("Deactivation step failed: {step}")),
            ),
            Outcome::Unchanged | Outcome::Refused => {}
        }
        changes.push("isActive");
    }

    let text: Option<String> = if has_updates {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "UPDATE users AS u SET
               email = CASE WHEN $2 THEN $3 ELSE u.email END,
               is_admin = coalesce($4, u.is_admin),
               install_models = coalesce($5, u.install_models),
               password_hash = coalesce($6, u.password_hash),
               updated_at = now()
             WHERE u.id = $1::uuid RETURNING {}",
            public_user_json()
        )))
        .bind(&id)
        .bind(e.email.is_some())
        .bind(e.email)
        .bind(e.is_admin)
        .bind(e.install_models)
        .bind(hash)
        .fetch_optional(db)
        .await?
    } else {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {} FROM users u WHERE u.id = $1::uuid LIMIT 1",
            public_user_json()
        )))
        .bind(&id)
        .fetch_optional(db)
        .await?
    };
    let Some(text) = text else {
        return Ok(error(StatusCode::NOT_FOUND, "User not found"));
    };
    let mut user = one(text)?;
    // Admin rights are fixed on a gateway connection at auth: reconnect it.
    if e.is_admin.is_some_and(|a| a != was_admin) {
        on_user_changed(&state, &id);
    }

    let mut details = json!({
        "changes": changes,
        "targetUser": user["username"],
        "byAdmin": admin,
    });
    if !warnings.is_empty() {
        details["warnings"] = json!(warnings);
        user["warnings"] = json!(warnings);
    }
    log(
        db,
        admin,
        "user_updated",
        user["id"].as_str().unwrap_or(&id),
        &details,
    )
    .await?;
    Ok(Reply::ok(user))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_distinguishes_omission_false_and_empty_email() {
        let empty = Map::new();
        let omitted = edit(&empty).unwrap();
        assert!(omitted.email.is_none() && omitted.password.is_none());
        assert!(omitted.is_admin.is_none() && omitted.is_active.is_none());
        assert!(omitted.install_models.is_none());

        let body =
            json!({"email": "", "isAdmin": false, "isActive": false, "installModels": false});
        let parsed = edit(body.as_object().unwrap()).unwrap();
        assert_eq!(parsed.email, Some(""));
        assert_eq!(parsed.is_admin, Some(false));
        assert_eq!(parsed.is_active, Some(false));
        assert_eq!(parsed.install_models, Some(false));
    }

    #[test]
    fn edit_rejects_null_and_coerced_fields() {
        for key in ["isAdmin", "isActive", "installModels"] {
            for value in [
                Value::Null,
                json!(0),
                json!(1),
                json!("false"),
                json!([]),
                json!({}),
            ] {
                let body = [(key.to_owned(), value)].into_iter().collect();
                assert!(
                    matches!(edit(&body), Err(Failure::Validation(_))),
                    "{body:?}"
                );
            }
        }
        for key in ["email", "password"] {
            for value in [Value::Null, json!(false), json!(8), json!([]), json!({})] {
                let body = [(key.to_owned(), value)].into_iter().collect();
                assert!(
                    matches!(edit(&body), Err(Failure::Validation(_))),
                    "{body:?}"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn password_hash_yields_the_worker_and_skips_empty() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let other_ran = AtomicBool::new(false);
        let (hashed, ()) = tokio::join!(
            async {
                let hash = password_hash(Some("correct horse")).await;
                (hash, other_ran.load(Ordering::SeqCst))
            },
            async { other_ran.store(true, Ordering::SeqCst) },
        );
        let (hash, ran_meanwhile) = hashed;
        assert!(ran_meanwhile, "hashing blocked the only Tokio worker");
        let hash = hash.unwrap().unwrap();
        assert!(octipus_security::password::verify_password(
            "correct horse",
            &hash
        ));
        assert!(password_hash(Some("")).await.unwrap().is_none());
        assert!(password_hash(None).await.unwrap().is_none());
    }

    #[test]
    fn password_minimum_uses_javascript_utf16_units() {
        for (password, valid) in [
            ("", false),
            ("1234567", false),
            ("12345678", true),
            ("😀😀😀", false),
            ("😀😀😀😀", true),
            ("😀😀😀a", false),
            ("😀😀😀ab", true),
        ] {
            let body = json!({"password": password});
            assert_eq!(
                edit(body.as_object().unwrap()).is_ok(),
                valid,
                "{password:?}"
            );
        }
    }
}
