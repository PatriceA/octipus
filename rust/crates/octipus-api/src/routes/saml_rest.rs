//! SAML 2.0 SP-initiated sign-in (src/api/routes/saml.ts): the SP metadata,
//! the redirect to the org's `IdP` and the assertion consumer, which signs
//! in (or provisions, JIT) a member of the org. The XML work is
//! `octipus_security::saml`; sessions are the shared `SessionManager` port.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_security::saml::{
    Field, Idp, OrgSamlConfig, Sp, map_attr, parse_login_response, safe_relay_state,
};
use octipus_security::tokens::{request_is_https, session_cookie};
use serde_json::{Map, Value, json};

use super::devices::{self, NewSession};
use super::scim::local_username_error;
use crate::AppState;
use crate::pipeline::{ClientAddr, Failure, Native, Reply, explicit};

const VALIDATION_FAILED: &str = "SAML response validation failed";

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

/// `set.status = status; return 'text'`.
fn text(status: StatusCode, body: &'static str) -> Response {
    explicit(
        status,
        ([(header::CONTENT_TYPE, "text/plain;charset=utf-8")], body).into_response(),
    )
}

fn not_found() -> Response {
    text(StatusCode::NOT_FOUND, "Not found")
}

fn error(status: StatusCode, message: &str) -> Response {
    Reply::status(status, json!({ "error": message })).into_response()
}

/// `getOrgConfig`: the org and its SSO row, when SAML is enabled.
async fn org_config(
    native: &Native,
    slug: &str,
) -> Result<Option<(String, OrgSamlConfig)>, Failure> {
    type Row = (
        String,
        Option<bool>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT o.id::text, c.saml_enabled, c.saml_entity_id, c.saml_sso_url, c.saml_x509_cert,
                c.saml_attribute_map::text
         FROM organizations o LEFT JOIN org_sso_config c ON c.org_id = o.id
         WHERE o.slug = $1 LIMIT 1",
    )
    .bind(slug)
    .fetch_optional(&native.db)
    .await?;
    let Some((id, Some(true), entity, sso, cert, map)) = row else {
        return Ok(None);
    };
    let map = match map.and_then(|m| serde_json::from_str(&m).ok()) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    Ok(Some((
        id,
        OrgSamlConfig {
            saml_enabled: true,
            saml_entity_id: entity,
            saml_sso_url: sso,
            saml_x509_cert: cert,
            saml_attribute_map: map,
        },
    )))
}

/// `buildSp`: `config.oauth.publicUrl ?? https://<Host>`.
// ponytail: an empty `oauth.publicUrl` (the registry default) counts as
// unset; Node's `??` keeps `''` only when it was configured explicitly.
async fn sp(native: &Native, headers: &HeaderMap, slug: &str) -> Sp {
    let public = native.settings().current().await.and_then(|s| {
        s.service
            .get("oauth.publicUrl")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
    });
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    Sp::for_org(public.as_deref(), host, slug)
}

/// `GET /api/saml/{orgSlug}/metadata`.
pub(crate) async fn metadata(
    State(state): State<Arc<AppState>>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let native = native(&state)?;
    if org_config(native, &slug).await?.is_none() {
        return Ok(not_found());
    }
    let xml = sp(native, &headers, &slug).await.metadata_xml();
    Ok((
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        xml,
    )
        .into_response())
}

/// `GET /api/saml/{orgSlug}/login`: 302 to the `IdP` with an `AuthnRequest`.
pub(crate) async fn login(
    State(state): State<Arc<AppState>>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let native = native(&state)?;
    let Some((_, cfg)) = org_config(native, &slug).await? else {
        return Ok(not_found());
    };
    let sp = sp(native, &headers, &slug).await;
    let id = format!("_{}", uuid::Uuid::new_v4());
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let url = Idp::from_config(&cfg).and_then(|idp| sp.login_request_redirect_url(&idp, &id, &now));
    match url.map(|u| HeaderValue::from_str(&u)) {
        Ok(Ok(location)) => Ok(explicit(
            StatusCode::FOUND,
            (
                [
                    (header::LOCATION, location),
                    (
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/plain;charset=utf-8"),
                    ),
                ],
                "",
            )
                .into_response(),
        )),
        Ok(Err(e)) => {
            tracing::error!(err = %e, org_slug = slug, "SAML login request failed");
            Ok(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SAML login request failed",
            ))
        }
        Err(e) => {
            tracing::error!(err = %e, org_slug = slug, "SAML login request failed");
            Ok(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SAML login request failed",
            ))
        }
    }
}

/// The ACS body (`t.Any()`): a JSON object, else form fields.
fn form(bytes: &Bytes) -> Map<String, Value> {
    if let Ok(Value::Object(m)) = serde_json::from_slice(bytes) {
        return m;
    }
    url::form_urlencoded::parse(bytes)
        .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
        .collect()
}

/// `POST /api/saml/{orgSlug}/acs`.
pub(crate) async fn acs(
    State(state): State<Arc<AppState>>,
    Extension(ClientAddr(ip)): Extension<ClientAddr>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, Failure> {
    let native = native(&state)?;
    let Some((org, cfg)) = org_config(native, &slug).await? else {
        return Ok(not_found());
    };
    let body = form(&bytes);
    // Node's `try` covers everything below: any throw is the same 401.
    match consume(native, &headers, ip.as_deref(), &slug, &org, &cfg, &body).await {
        Ok(res) => Ok(res),
        Err(e) => {
            tracing::error!(err = %e, org_slug = slug, "SAML ACS failed");
            Ok(error(StatusCode::UNAUTHORIZED, VALIDATION_FAILED))
        }
    }
}

/// The org member the response names: an existing local member, or a new
/// account provisioned with its membership (JIT); else the refusal.
async fn account(
    db: &sqlx::PgPool,
    org: &str,
    slug: &str,
    username: &str,
    email: Option<&str>,
) -> Result<Result<(String, bool), Response>, String> {
    let s = |e: sqlx::Error| e.to_string();
    let existing: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT id::text, kind::text, is_active FROM users WHERE username = $1 LIMIT 1",
    )
    .bind(username)
    .fetch_optional(db)
    .await
    .map_err(s)?;
    Ok(match existing {
        Some((id, kind, _)) if kind == "remote" => {
            tracing::warn!(
                user_id = id,
                org_slug = slug,
                "SAML login refused: remote member"
            );
            return Ok(Err(error(
                StatusCode::FORBIDDEN,
                "Members from other installs cannot sign in here",
            )));
        }
        Some((id, _, active)) => {
            let member: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM org_members WHERE org_id = $1::uuid AND user_id = $2::uuid)",
            )
            .bind(org)
            .bind(&id)
            .fetch_one(db)
            .await
            .map_err(s)?;
            if !member {
                tracing::warn!(
                    user_id = id,
                    org_slug = slug,
                    "SAML login refused: account is not a member of this organization"
                );
                return Ok(Err(error(
                    StatusCode::FORBIDDEN,
                    "Account is not a member of this organization",
                )));
            }
            Ok((id, active))
        }
        None => {
            // JIT: the account and its membership commit together.
            let mut tx = db.begin().await.map_err(s)?;
            let id: String = sqlx::query_scalar(
                "INSERT INTO users (username, email, is_admin, is_active, password_hash)
                 VALUES ($1, $2, false, true, NULL) RETURNING id::text",
            )
            .bind(username)
            .bind(email)
            .fetch_one(&mut *tx)
            .await
            .map_err(s)?;
            sqlx::query("INSERT INTO org_members (org_id, user_id, role) VALUES ($1::uuid, $2::uuid, 'member')")
                .bind(org)
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(s)?;
            tx.commit().await.map_err(s)?;
            Ok((id, true))
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn consume(
    native: &Native,
    headers: &HeaderMap,
    ip: Option<&str>,
    slug: &str,
    org: &str,
    cfg: &OrgSamlConfig,
    body: &Map<String, Value>,
) -> Result<Response, String> {
    let sp = sp(native, headers, slug).await;
    let idp = Idp::from_config(cfg).map_err(|e| e.to_string())?;
    let saml = body.get("SAMLResponse").and_then(Value::as_str);
    let parsed = parse_login_response(saml, &sp, &idp, chrono::Utc::now().timestamp_millis())
        .map_err(|e| e.to_string())?;
    let username = map_attr(&parsed, &cfg.saml_attribute_map, Field::Username);
    let email = map_attr(&parsed, &cfg.saml_attribute_map, Field::Email);
    let Some(username) = username else {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "SAML response did not yield a username (set attributeMap.username)",
        ));
    };
    if let Some(message) = local_username_error(&username) {
        return Ok(error(StatusCode::BAD_REQUEST, message));
    }
    let (user, active) = match account(&native.db, org, slug, &username, email.as_deref()).await? {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    if !active {
        tracing::warn!(
            user_id = user,
            org_slug = slug,
            "SAML login refused: account is disabled"
        );
        return Ok(error(StatusCode::FORBIDDEN, "Account is disabled"));
    }
    let agent = headers
        .get(header::USER_AGENT)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let opts = NewSession {
        ip,
        user_agent: agent.as_deref(),
        ..NewSession::default()
    };
    let (token, _) = devices::create(native, &user, &opts)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Account is disabled")?;
    let relay = safe_relay_state(body.get("RelayState").and_then(Value::as_str));
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok());
    let cookie = session_cookie(&token, request_is_https(proto, false), None);
    let cookie = HeaderValue::from_str(&cookie).map_err(|e| e.to_string())?;
    let location = HeaderValue::from_str(relay).map_err(|e| e.to_string())?;
    Ok(explicit(
        StatusCode::FOUND,
        (
            [
                (header::SET_COOKIE, cookie),
                (header::LOCATION, location),
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain;charset=utf-8"),
                ),
            ],
            "",
        )
            .into_response(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acs_body_is_json_or_form() {
        let f = form(&Bytes::from_static(b"RelayState=%2Fx&SAMLResponse=PHNh"));
        assert_eq!(f.get("RelayState"), Some(&json!("/x")));
        let j = form(&Bytes::from_static(br#"{"RelayState":"/y"}"#));
        assert_eq!(j.get("RelayState"), Some(&json!("/y")));
    }
}
