//! `GET /api/auth/oauth/{provider}/authorize` and `/status`
//! (src/api/routes/oauth.ts) over the vault rows and `oauth:state:*` keys
//! Node reads, so a flow started here finishes in either process.
//!
//! The callback, the accounts list, default selection and disconnect are
//! not here: they change or read what Node's calendar caches (consistency
//! audit §2.2, `conformance/test/consistency-audit.test.ts`) and move with
//! the calendar group.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_core::config::Config;
use octipus_security::crypto::{base64url, random_bytes, sha256_hex};
use octipus_security::tokens::request_is_https;
use serde_json::{Value, json};

use super::notes::utf16_len;
use crate::AppState;
use crate::oauth::OAuthManager;
use crate::pipeline::{Failure, Native, Principal, Reply};

const SUPPORTED: [&str; 2] = ["google", "microsoft"];
/// `OAUTH_BROWSER_COOKIE` and its `MAX_AGE_SECONDS`.
const BROWSER_COOKIE: &str = "octipus_oauth_browser";
const BROWSER_MAX_AGE: u32 = 600;

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

async fn manager(native: &Native) -> Result<OAuthManager, Failure> {
    Ok(OAuthManager::new(
        native.db.clone(),
        native.vault_keys().await?,
    ))
}

/// `browserNonceOf`: the first cookie of that name decides.
fn browser_nonce(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(header::COOKIE)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default();
    let value = raw.split(';').find_map(|part| {
        let mut kv = part.trim().splitn(2, '=');
        (kv.next() == Some(BROWSER_COOKIE)).then(|| kv.next().unwrap_or_default().to_owned())
    })?;
    (value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then_some(value)
}

/// `bindBrowser`: `(binding, Set-Cookie)`.
fn bind_browser(headers: &HeaderMap) -> Result<(String, String), Failure> {
    let nonce = match browser_nonce(headers) {
        Some(n) => n,
        None => base64url(&random_bytes::<32>().map_err(|e| Failure::internal(e.to_string()))?),
    };
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok());
    let secure = if request_is_https(proto, false) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{BROWSER_COOKIE}={nonce}; HttpOnly; SameSite=Lax; Path=/api; Max-Age={BROWSER_MAX_AGE}{secure}"
    );
    Ok((sha256_hex(nonce.as_bytes()), cookie))
}

/// `config.oauth.publicUrl || http://localhost:<api.port>`.
async fn public_url(native: &Native) -> Result<String, Failure> {
    let configured = native
        .settings()
        .current()
        .await
        .and_then(|s| {
            s.service
                .get("oauth.publicUrl")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|u| !u.is_empty());
    if let Some(url) = configured {
        return Ok(url);
    }
    let api = Config::from_env_requiring(native.settings().env(), &[])
        .map_err(|e| Failure::internal(e.to_string()))?
        .api;
    Ok(format!("http://localhost:{}", api.port))
}

/// `GET /api/auth/oauth/{provider}/authorize[?addAccount]`.
pub(crate) async fn authorize(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(provider): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    // `t.Object({ addAccount: t.Optional(t.String({ maxLength: 5 })) })`.
    let add = url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
        .find(|(k, _)| k == "addAccount")
        .map(|(_, v)| v.into_owned());
    let add = add.as_deref();
    if add.is_some_and(|a| utf16_len(a) > 5) {
        return Err(Failure::Validation("query".into()));
    }
    let Some(user) = principal.user.as_ref().map(|u| u.id.as_str()) else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Authentication required").into_response());
    };
    if !SUPPORTED.contains(&provider.as_str()) {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            &format!(
                "Unsupported provider: {provider}. Supported: {}",
                SUPPORTED.join(", ")
            ),
        )
        .into_response());
    }
    let native = native(&state)?;
    let (binding, cookie) = bind_browser(&headers)?;
    let url = manager(native)
        .await?
        .authorization_url(
            user,
            &provider,
            &binding,
            add == Some("true"),
            &public_url(native).await?,
        )
        .await?;
    Ok(match url {
        Ok(url) => (
            [(
                header::SET_COOKIE,
                HeaderValue::from_str(&cookie).map_err(|e| Failure::internal(e.to_string()))?,
            )],
            Reply::ok(json!({ "url": url })),
        )
            .into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, &message).into_response(),
    })
}

/// `GET /api/auth/oauth/{provider}/status`: `getConnectionStatus`.
pub(crate) async fn status(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(provider): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref().map(|u| u.id.as_str()) else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Authentication required"));
    };
    if !SUPPORTED.contains(&provider.as_str()) {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            &format!("Unsupported provider: {provider}"),
        ));
    }
    let native = native(&state)?;
    Ok(Reply::ok(
        manager(native)
            .await?
            .connection_status(user, &provider)
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_cookie_is_reused_only_when_well_formed() {
        let mut h = HeaderMap::new();
        let nonce = "a".repeat(43);
        h.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("x=1; {BROWSER_COOKIE}={nonce}")).unwrap(),
        );
        assert_eq!(browser_nonce(&h).as_deref(), Some(nonce.as_str()));
        let (binding, cookie) = bind_browser(&h).unwrap();
        assert_eq!(binding, sha256_hex(nonce.as_bytes()));
        assert!(cookie.ends_with("Path=/api; Max-Age=600"));
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("octipus_oauth_browser=short"),
        );
        assert_eq!(browser_nonce(&h), None);
    }
}
