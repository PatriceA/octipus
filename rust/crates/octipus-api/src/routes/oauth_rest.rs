//! `GET /api/auth/oauth/{provider}/authorize` and `/status`
//! (src/api/routes/oauth.ts) over the vault rows and `oauth:state:*` keys
//! Node reads, so a flow started here finishes in either process.
//!
//! The callback, the accounts list, default selection and disconnect
//! (`accounts`) change what the native calendar list cache keeps, and drop it.

use std::sync::Arc;

mod accounts;
pub(crate) use accounts::{
    account_role, deactivate, normalize_account, other_accounts, same_browser,
};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_core::config::Config;
use octipus_security::crypto::{base64url, random_bytes, sha256_hex};
use octipus_security::tokens::request_is_https;
use serde_json::{Value, json};

use super::notes::utf16_len;
use crate::AppState;
use crate::mcp_oauth;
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
pub(crate) fn bind_browser(headers: &HeaderMap) -> Result<(String, String), Failure> {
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
    if let Some(url) = configured_url(native).await {
        return Ok(url);
    }
    Ok(format!("http://localhost:{}", api_port(native)?))
}

/// `oauth.publicUrl`, when it is set.
async fn configured_url(native: &Native) -> Option<String> {
    native
        .settings()
        .current()
        .await
        .and_then(|s| {
            s.service
                .get("oauth.publicUrl")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|u| !u.is_empty())
}

fn api_port(native: &Native) -> Result<u16, Failure> {
    Ok(Config::from_env_requiring(native.settings().env(), &[])
        .map_err(|e| Failure::internal(e.to_string()))?
        .api
        .port)
}

/// Where the sign-in service of an MCP server sends the person back, and
/// whether that address is a configured public one. Services accept only https
/// and the person's own machine, so without `oauth.publicUrl` the address of
/// the page decides.
pub(crate) async fn return_address(
    native: &Native,
    headers: &HeaderMap,
) -> Result<Result<(String, bool), String>, Failure> {
    if let Some(url) = configured_url(native).await {
        let public = url.starts_with("https://");
        return Ok(Ok((url.trim_end_matches('/').to_owned(), public)));
    }
    let port = api_port(native)?;
    let local = |host: &str| format!("http://{host}:{port}");
    let page = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(|o| url::Url::parse(o).ok())
        .filter(|o| matches!(o.scheme(), "http" | "https"));
    let Some(page) = page else {
        return Ok(Ok((local("localhost"), false)));
    };
    let loopback = match page.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => page.host_str(),
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => page.host_str(),
        // `tauri.localhost` is the desktop app on Windows.
        Some(url::Host::Domain(name)) if name == "localhost" || name.ends_with(".localhost") => {
            Some("localhost")
        }
        _ => None,
    };
    Ok(if let Some(host) = loopback {
        Ok((local(host), false))
    } else if page.scheme() == "https" {
        Ok((page.origin().ascii_serialization(), false))
    } else {
        Err(format!(
            "Sign-in services send people back only to an https address or to their own machine, not to {}. Open Octipus at {} on the machine it runs on, or put it behind https and set its public address (oauth.publicUrl).",
            page.origin().ascii_serialization(),
            local("localhost")
        ))
    })
}

/// `GET /api/auth/oauth/mcp_<service>/client.json` (public): Octipus as an OAuth client,
/// for services that take the address of this document as the client id.
pub(crate) async fn client_document(
    State(state): State<Arc<AppState>>,
    Path(segment): Path<String>,
) -> Result<Reply, Failure> {
    let url = configured_url(native(&state)?).await;
    let known = |u: &String| u.starts_with("https://") && segment.starts_with(mcp_oauth::SEGMENT);
    let Some(base) = url.filter(known) else {
        return Ok(error(StatusCode::NOT_FOUND, "No public address is set"));
    };
    let base = base.trim_end_matches('/');
    let redirect = mcp_oauth::callback(base, &segment);
    let mut body = mcp_oauth::client_description(&redirect, "none");
    body["client_id"] = mcp_oauth::client_document(base, &segment).into();
    Ok(Reply::ok(body))
}

/// The callback of an MCP server's sign-in.
async fn mcp_callback(
    state: Arc<AppState>,
    segment: String,
    query: &str,
    headers: &HeaderMap,
) -> Result<Response, Failure> {
    let mut returned = mcp_oauth::Returned::default();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match &*k {
            "code" => &mut returned.code,
            "state" => &mut returned.state,
            "error" => &mut returned.error,
            "error_description" => &mut returned.description,
            "iss" => &mut returned.issuer,
            _ => continue,
        };
        if slot.replace(v.into_owned()).is_some() {
            return Err(Failure::Validation("query".into()));
        }
    }
    let browser = browser_nonce(headers).map(|n| sha256_hex(n.as_bytes()));
    match mcp_oauth::finish(state, segment, returned, browser).await {
        Ok(done) => popup_page(
            StatusCode::OK,
            true,
            &format!("Signed in to {}", done.name),
            &done.problem.as_ref().map_or_else(
                || "You can close this window.".to_owned(),
                |why| format!("But the server does not connect: {why}"),
            ),
            &json!({ "type": "oauth_callback", "provider": "mcp", "success": true }),
            done.problem.is_none().then_some(2000),
        ),
        Err(message) => popup_page(
            StatusCode::BAD_REQUEST,
            false,
            "Sign-in failed",
            &message,
            &json!({ "type": "oauth_callback", "success": false, "error": message }),
            None,
        ),
    }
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

/// `GET /api/auth/oauth/{provider}/callback` (public: the state proves the user).
pub(crate) async fn callback(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    if provider.starts_with(mcp_oauth::SEGMENT) {
        return mcp_callback(state, provider, &raw.unwrap_or_default(), &headers).await;
    }
    // `t.Object({ code?, state?, error?, error_description? })`: a repeated key is an array.
    let mut q: [Option<String>; 4] = Default::default();
    for (k, v) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        let Some(i) = ["code", "state", "error", "error_description"]
            .iter()
            .position(|n| *n == k)
        else {
            continue;
        };
        if q[i].replace(v.into_owned()).is_some() {
            return Err(Failure::Validation("query".into()));
        }
    }
    let [code, st, err, err_desc] = q;
    let page = |status: StatusCode, ok: bool, message: &str| {
        let safe: String = provider.chars().filter(char::is_ascii_alphabetic).collect();
        let (heading, detail, msg, close) = if ok {
            let mut name = safe.clone();
            if let Some(f) = name.get_mut(..1) {
                f.make_ascii_uppercase();
            }
            (
                format!("{name} Connected"),
                "You can close this window.".to_owned(),
                json!({ "type": "oauth_callback", "provider": safe, "success": true }),
                Some(2000),
            )
        } else {
            (
                "Connection Failed".to_owned(),
                message.to_owned(),
                json!({ "type": "oauth_callback", "success": false, "error": message }),
                None,
            )
        };
        popup_page(status, ok, &heading, &detail, &msg, close)
    };
    if !SUPPORTED.contains(&provider.as_str()) {
        return page(
            StatusCode::BAD_REQUEST,
            false,
            &format!("Unsupported provider: {provider}"),
        );
    }
    if let Some(e) = err.as_deref().filter(|e| !e.is_empty()) {
        let why = err_desc.as_deref().filter(|d| !d.is_empty()).unwrap_or(e);
        return page(
            StatusCode::OK,
            false,
            &format!("Authorization denied: {why}"),
        );
    }
    let (Some(code), Some(st)) = (code.filter(|c| !c.is_empty()), st.filter(|s| !s.is_empty()))
    else {
        return page(
            StatusCode::BAD_REQUEST,
            false,
            "Missing authorization code or state",
        );
    };
    let native = native(&state)?;
    let binding = browser_nonce(&headers).map(|n| sha256_hex(n.as_bytes()));
    let done = match accounts::Accounts::of(native).await {
        Ok(a) => {
            a.exchange_code(
                &provider,
                &code,
                &st,
                binding.as_deref(),
                &public_url(native).await?,
            )
            .await
        }
        Err(e) => Err(e.to_string()),
    };
    match done {
        Ok(_) => page(StatusCode::OK, true, ""),
        Err(message) => page(StatusCode::BAD_REQUEST, false, &message),
    }
}

/// `sendPopupCallback`: the page that tells the opener and (on success) closes.
fn popup_page(
    status: StatusCode,
    ok: bool,
    heading: &str,
    detail: &str,
    message: &Value,
    close_after_ms: Option<u32>,
) -> Result<Response, Failure> {
    const STYLE: &str = "body{font-family:system-ui,sans-serif;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;background:#f9fafb}
.card{text-align:center;padding:2rem;background:#fff;border-radius:12px;box-shadow:0 1px 3px rgba(0,0,0,.1);max-width:400px}
.icon{font-size:3rem;margin-bottom:1rem}h2{margin:0 0 .5rem;color:#111827}
p{margin:0;word-break:break-word;color:#6b7280}.error p{color:#dc2626}";
    let esc = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
    };
    let nonce = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        random_bytes::<16>().map_err(|e| Failure::internal(e.to_string()))?,
    );
    let script_json = message
        .to_string()
        .replace('<', "\\u003c")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let close = close_after_ms.map_or_else(String::new, |ms| {
        format!("setTimeout(function () {{ window.close(); }}, {ms});")
    });
    let html = format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>{h}</title><style>{STYLE}</style></head>\n<body><div class=\"card{cls}\">\n<div class=\"icon\">{icon}</div>\n<h2>{h}</h2>\n<p>{d}</p>\n</div>\n<script nonce=\"{nonce}\">\ntry {{ if (window.opener) window.opener.postMessage({script_json}, window.location.origin); }} catch (_) {{}}\n{close}\n</script>\n</body></html>",
        h = esc(heading),
        d = esc(detail),
        cls = if ok { "" } else { " error" },
        icon = if ok { "&#10004;" } else { "&#10008;" },
    );
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    let mut res = (status, html).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        "content-security-policy",
        HeaderValue::from_str(&csp).map_err(|e| Failure::internal(e.to_string()))?,
    );
    Ok(res)
}

/// The signed-in caller and a supported provider, else Node's 401/400.
fn caller<'a>(principal: &'a Principal, provider: &str) -> Result<&'a str, Reply> {
    let Some(user) = principal.user.as_ref().map(|u| u.id.as_str()) else {
        return Err(error(StatusCode::UNAUTHORIZED, "Authentication required"));
    };
    if !SUPPORTED.contains(&provider) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            &format!("Unsupported provider: {provider}"),
        ));
    }
    Ok(user)
}

/// `GET /api/auth/oauth/{provider}/accounts`.
pub(crate) async fn accounts_list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(provider): Path<String>,
) -> Result<Reply, Failure> {
    let user = match caller(&principal, &provider) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let list = accounts::Accounts::of(native(&state)?)
        .await?
        .list(user, &provider)
        .await?;
    Ok(Reply::ok(json!({ "provider": provider, "accounts": list })))
}

/// `t.Object({ account: t.String({ minLength, maxLength }) })` members; an
/// empty body is `undefined`.
fn account_member(bytes: &Bytes, required: bool, min: usize) -> Result<Option<String>, Failure> {
    let invalid = || Failure::Validation("body".into());
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return if required { Err(invalid()) } else { Ok(None) };
    }
    let Ok(Value::Object(b)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(invalid());
    };
    match b.get("account") {
        None if !required => Ok(None),
        Some(Value::String(s)) if (min..=320).contains(&utf16_len(s)) => Ok(Some(s.clone())),
        _ => Err(invalid()),
    }
}

/// `POST /api/auth/oauth/{provider}/accounts/default` `{ account }`.
pub(crate) async fn accounts_default(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(provider): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let raw = account_member(&bytes, true, 3)?;
    let user = match caller(&principal, &provider) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let Some(account) = normalize_account(raw.map(Value::from).as_ref()) else {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "account must be an email address",
        ));
    };
    let done = accounts::Accounts::of(native(&state)?)
        .await?
        .set_default(user, &provider, &account)
        .await?;
    Ok(match done {
        Ok(()) => Reply::ok(json!({ "success": true, "provider": provider, "account": account })),
        Err(m) => error(StatusCode::NOT_FOUND, &m),
    })
}

/// `POST /api/auth/oauth/{provider}/disconnect` `{ account? }`.
pub(crate) async fn disconnect(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(provider): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let raw = account_member(&bytes, false, 0)?;
    let user = match caller(&principal, &provider) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let account = match raw {
        None => None,
        Some(a) => match normalize_account(Some(&Value::from(a))) {
            Some(a) => Some(a),
            None => {
                return Ok(error(
                    StatusCode::BAD_REQUEST,
                    "account must be an email address",
                ));
            }
        },
    };
    let done = accounts::Accounts::of(native(&state)?)
        .await?
        .revoke(user, &provider, account.as_deref())
        .await?;
    Ok(match done {
        Ok(()) => {
            let mut out = json!({ "success": true, "provider": provider });
            if let Some(a) = account {
                out["account"] = a.into();
            }
            Reply::ok(out)
        }
        Err(m) => error(StatusCode::NOT_FOUND, &m),
    })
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
