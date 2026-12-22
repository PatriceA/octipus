//! src/security/credential-connections.ts as the plugin host's
//! `connections:read` uses it: the caller's connection profiles (the
//! operator file, then the vault's API connections), and one authenticated
//! GET bound to a profile's origin and path prefix (bearer, basic, header,
//! header-template, Login and Login-token authentication; system or pinned
//! TLS from src/security/connection-tls.ts; public or operator networks),
//! with every credential variant masked out of the answer.
//!
//! The profile schemas are checked field by field like their zod schemas
//! (src/shared/api-connection.ts, header-template.ts, login-token-auth.ts).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::pipeline::{Failure, Native};
use crate::routes::vault;

pub(crate) mod git;
pub(crate) mod mcp;

/// `connectionAuthSchema`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Auth {
    Login {},
    LoginToken(Box<TokenAuth>),
    HeaderTemplate {
        name: String,
        template: String,
    },
    Bearer {},
    BasicToken {},
    Basic {
        #[serde(default)]
        username: Option<String>,
        #[serde(default, rename = "usernameCredential")]
        username_credential: Option<String>,
    },
    Header {
        name: String,
        #[serde(default)]
        prefix: String,
    },
}

fn d_username() -> String {
    "username".into()
}
fn d_password() -> String {
    "password".into()
}
fn d_access() -> String {
    "access_token".into()
}
fn d_refresh() -> String {
    "refresh_token".into()
}
fn d_expires() -> String {
    "expires_in".into()
}
fn d_refresh_request() -> String {
    "refreshToken".into()
}
const fn d_ttl() -> f64 {
    240.0
}

/// `loginTokenAuthSchema` (without its `type`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct TokenAuth {
    login_path: String,
    #[serde(default)]
    refresh_path: Option<String>,
    #[serde(default = "d_username")]
    username_field: String,
    #[serde(default = "d_password")]
    password_field: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default = "d_access")]
    access_token_field: String,
    #[serde(default = "d_refresh")]
    refresh_token_field: String,
    #[serde(default = "d_expires")]
    expires_in_field: String,
    #[serde(default = "d_refresh_request")]
    refresh_token_request_field: String,
    #[serde(default = "d_ttl")]
    session_ttl_seconds: f64,
    #[serde(default)]
    csrf: Option<Csrf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Csrf {
    query: String,
    header: String,
}

/// `connectionTlsSchema`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
enum Tls {
    System {},
    Pinned {
        #[serde(rename = "certificateSha256")]
        certificate_sha256: String,
    },
}

fn d_operator() -> String {
    "operator".into()
}
fn d_root() -> String {
    "/".into()
}

/// A profile's `http` (`connectionProfileSchema.http`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Http {
    pub(crate) origin: String,
    auth: Auth,
    #[serde(default)]
    headers: Option<Map<String, Value>>,
    #[serde(default)]
    tls: Option<Tls>,
    #[serde(default, rename = "allowInsecureHttp")]
    insecure_ok: bool,
    #[serde(default = "d_operator")]
    network_policy: String,
    #[serde(default = "d_root")]
    pub(crate) path_prefix: String,
    pub(crate) methods: Vec<String>,
    /// Connection Git ([`git::fetch`]) is enabled for this profile.
    #[serde(default)]
    git: bool,
    /// Where Connection Git may work without account authority.
    #[serde(default)]
    repository_roots: Vec<String>,
    /// The MCP servers whose HTTP transport this profile authenticates.
    #[serde(default)]
    pub(crate) mcp_servers: Vec<String>,
}

/// `ConnectionProfile`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Profile {
    pub(crate) id: String,
    pub(crate) user_id: String,
    pub(crate) workspace_id: Option<String>,
    pub(crate) credential: String,
    #[serde(default)]
    pub(crate) http: Option<Http>,
    #[serde(default)]
    pub(crate) stdio: Vec<StdioBinding>,
}

/// A profile's `stdio` entry: the one local MCP server, exactly as
/// configured, that receives the credential in `envName`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StdioBinding {
    pub(crate) server_id: String,
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env_name: String,
    pub(crate) cwd: String,
    #[serde(default)]
    pub(crate) env: std::collections::BTreeMap<String, String>,
}

/// An RFC 7230 token: `!#$%&'*+.^_|~`, the backtick, digits, letters and `-`.
fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&b))
}

fn id_ok(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Any character outside printable ASCII (`/[\x00-\x1f\x7f-￿]/`).
fn unprintable(s: &str) -> bool {
    s.chars().any(|c| !(' '..='~').contains(&c))
}

/// `headerTemplateReferences`: the two `<NAME>` references, or `None` (Node throws).
fn template_references(template: &str) -> Option<Vec<String>> {
    if template.contains("{{")
        || template.contains("${")
        || template.encode_utf16().count() > 2000
        || unprintable(template)
    {
        return None;
    }
    let mut refs = vec![];
    let mut rest = String::new();
    let mut i = 0;
    let b = template.as_bytes();
    while i < b.len() {
        if b[i] == b'<'
            && let Some(len) = template[i + 1..].find(['<', '>'])
            && b[i + 1 + len] == b'>'
            && len > 0
        {
            refs.push(template[i + 1..i + 1 + len].to_owned());
            i += len + 2;
            continue;
        }
        rest.push(b[i] as char);
        i += 1;
    }
    let ok_name = |n: &String| {
        (1..=128).contains(&n.len())
            && n.trim() == n
            && n.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_ .-".contains(&c))
    };
    (refs.len() == 2
        && refs[0] != refs[1]
        && refs.iter().all(ok_name)
        && !rest.contains(['<', '>']))
    .then_some(refs)
}

/// `renderHeaderTemplate`.
fn render_template(template: &str, values: &HashMap<String, String>) -> Option<String> {
    let mut out = template.to_owned();
    for name in template_references(template)? {
        out = out.replace(&format!("<{name}>"), values.get(&name)?);
    }
    Some(out)
}

/// `field` of login-token-auth.ts.
fn field_ok(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=80).contains(&b.len())
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
        && !["__proto__", "prototype", "constructor"].contains(&s)
}

/// `endpoint` of login-token-auth.ts.
fn endpoint_ok(s: &str) -> bool {
    (1..=1000).contains(&s.len())
        && s.starts_with('/')
        && !s.starts_with("//")
        && s[1..]
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_/-".contains(&c))
        && !s.contains("//")
        && !s.split('/').any(|p| p == "." || p == "..")
}

fn token_auth_ok(a: &TokenAuth) -> bool {
    let fields = [
        &a.username_field,
        &a.password_field,
        &a.access_token_field,
        &a.refresh_token_field,
        &a.expires_in_field,
        &a.refresh_token_request_field,
    ];
    endpoint_ok(&a.login_path)
        && a.refresh_path.as_deref().is_none_or(endpoint_ok)
        && fields.iter().all(|f| field_ok(f))
        && a.language.as_deref().is_none_or(|l| {
            (2..=20).contains(&l.len())
                && l.bytes()
                    .all(|c| c.is_ascii_alphabetic() || c == b'_' || c == b'-')
        })
        && a.session_ttl_seconds.fract() == 0.0
        && (15.0..=3600.0).contains(&a.session_ttl_seconds)
        && a.csrf.as_ref().is_none_or(|c| {
            let h = c.header.to_ascii_lowercase();
            field_ok(&c.query)
                && token(&c.header)
                && c.header.len() <= 100
                && h.starts_with("x-")
                && ![
                    "authorization",
                    "cookie",
                    "host",
                    "apikey",
                    "api-key",
                    "api_key",
                ]
                .iter()
                .any(|w| h.contains(w))
        })
        && a.username_field != a.password_field
        && !(a.language.is_some()
            && (a.username_field == "language" || a.password_field == "language"))
        && a.refresh_path.as_deref() != Some(a.login_path.as_str())
        && a.access_token_field != a.refresh_token_field
        && a.access_token_field != a.expires_in_field
        && a.refresh_token_field != a.expires_in_field
}

/// `publicConnectionHeadersSchema`.
fn public_headers_ok(h: &Map<String, Value>) -> bool {
    let names: Vec<String> = h.keys().map(|k| k.to_ascii_lowercase()).collect();
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    let forbidden = |n: &str| {
        [
            "authorization",
            "proxy-authorization",
            "cookie",
            "set-cookie",
            "host",
            "content-length",
            "transfer-encoding",
            "connection",
            "upgrade",
            "trailer",
            "te",
            "expect",
        ]
        .contains(&n)
            || ["key", "token", "secret"]
                .iter()
                .any(|w| n == *w || n.ends_with(&format!("-{w}")) || n.ends_with(&format!("_{w}")))
            || matches!(n, "apikey" | "api-key" | "api_key")
    };
    names.len() <= 16
        && unique.len() == names.len()
        && h.iter().all(|(k, v)| {
            token(k)
                && v.as_str()
                    .is_some_and(|s| s.len() <= 2000 && s.chars().all(|c| (' '..='~').contains(&c)))
        })
        && !names.iter().any(|n| forbidden(n))
}

/// The checks both profile schemas share; `vault`: the stricter
/// `apiConnectionSchema` refinements of a user-saved connection.
fn http_ok(h: &mut Http, vault: bool) -> bool {
    let Ok(u) = url::Url::parse(&h.origin) else {
        return false;
    };
    let methods = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"];
    let auth_name = match &h.auth {
        Auth::Header { name, .. } | Auth::HeaderTemplate { name, .. } => Some(name.clone()),
        _ => None,
    };
    let reserved = |n: &str| {
        let n = n.to_ascii_lowercase();
        [
            "host",
            "cookie",
            "content-length",
            "transfer-encoding",
            "connection",
            "proxy-authorization",
        ]
        .contains(&n.as_str())
            || (vault && n == "upgrade")
    };
    let auth_ok = match &h.auth {
        Auth::Header { name, .. } => token(name),
        Auth::HeaderTemplate { name, template } => {
            token(name)
                && template.encode_utf16().count() <= 2000
                && template_references(template).is_some()
        }
        Auth::Basic {
            username,
            username_credential,
        } => {
            let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.is_empty());
            usize::from(set(username)) + usize::from(set(username_credential)) == 1
        }
        Auth::LoginToken(a) => {
            token_auth_ok(a)
                && (!vault || {
                    let prefix = h.path_prefix.strip_suffix('/').unwrap_or(&h.path_prefix);
                    [Some(&a.login_path), a.refresh_path.as_ref()]
                        .into_iter()
                        .flatten()
                        .all(|p| {
                            prefix.is_empty() || p == prefix || p.starts_with(&format!("{prefix}/"))
                        })
                })
        }
        _ => true,
    };
    let tls_ok = match &mut h.tls {
        Some(Tls::Pinned { certificate_sha256 }) => {
            let ok = certificate_sha256.len() == 64
                && certificate_sha256.bytes().all(|c| c.is_ascii_hexdigit());
            *certificate_sha256 = certificate_sha256.to_ascii_lowercase();
            ok && u.scheme() == "https"
        }
        _ => true,
    };
    let prefix_ok = h.path_prefix.starts_with('/')
        && (!vault
            || (!h
                .path_prefix
                .contains(['\\', '?', '#', '%', '\0', '\r', '\n'])
                && !h.path_prefix.split('/').any(|p| p == ".." || p == ".")));
    u.origin().ascii_serialization() == h.origin
        && u.username().is_empty()
        && u.password().is_none()
        && (u.scheme() == "https" || (u.scheme() == "http" && h.insecure_ok))
        && !h.methods.is_empty()
        && h.methods.iter().all(|m| methods.contains(&m.as_str()))
        && matches!(h.network_policy.as_str(), "operator" | "public")
        && auth_ok
        && tls_ok
        && prefix_ok
        && auth_name.as_deref().is_none_or(|n| !reserved(n))
        && h.headers.as_ref().is_none_or(public_headers_ok)
        && (!vault
            || auth_name.as_deref().is_none_or(|n| {
                h.headers
                    .as_ref()
                    .is_none_or(|hs| !hs.keys().any(|k| k.eq_ignore_ascii_case(n)))
            }))
}

/// The operator file's path: `OCTIPUS_CONNECTIONS_FILE`, else
/// `~/.octipus/credential-connections.json`.
fn profiles_path(native: &Native) -> std::path::PathBuf {
    let env = native.settings().env();
    match env
        .get("OCTIPUS_CONNECTIONS_FILE")
        .filter(|p| !p.is_empty())
    {
        Some(p) => std::path::PathBuf::from(p),
        None => std::path::PathBuf::from(env.get("HOME").cloned().unwrap_or_default())
            .join(".octipus/credential-connections.json"),
    }
}

/// `readConnectionProfiles()`: every operator profile; `Err` is Node's throw.
pub(crate) async fn operator_profiles(native: &Native) -> Result<Vec<Profile>, String> {
    let path = profiles_path(native);
    tokio::task::spawn_blocking(move || file_profiles(&path))
        .await
        .map_err(|e| e.to_string())?
}

/// `readConnectionProfiles`: the operator file (owner-only, no group/other
/// write, no credential templates); a missing file is none.
fn file_profiles(path: &std::path::Path) -> Result<Vec<Profile>, String> {
    let invalid =
        || "Credential connection configuration is invalid or not operator-owned".to_owned();
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(invalid()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).ok();
        if !meta.is_file() || meta.mode() & 0o022 != 0 || uid.is_some_and(|u| meta.uid() != u) {
            return Err(invalid());
        }
    }
    let data: Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(invalid)?;
    octipus_artifacts::repository::assert_no_credential_templates(
        std::iter::empty::<&str>(),
        Some(&data),
    )
    .map_err(|_| invalid())?;
    let mut list: Vec<Profile> = serde_json::from_value(data).map_err(|_| invalid())?;
    let mut ids: Vec<&str> = list.iter().map(|p| p.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != list.len() {
        return Err(invalid());
    }
    for p in &mut list {
        // `envName: /^[A-Za-z_][A-Za-z0-9_]*$/`.
        let stdio_ok = p.stdio.iter().all(|b| {
            b.env_name
                .bytes()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
                && b.env_name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        });
        if !id_ok(&p.id)
            || p.user_id.is_empty()
            || p.credential.is_empty()
            || !stdio_ok
            || p.http.as_mut().is_some_and(|h| !http_ok(h, false))
        {
            return Err(invalid());
        }
    }
    Ok(list)
}

/// `principalCanUse` for a personal caller.
fn can_use(p: &Profile, user: &str, workspace: Option<&str>) -> bool {
    p.user_id == user
        && p.workspace_id
            .as_deref()
            .is_none_or(|w| Some(w) == workspace)
}

/// A vault row's name, scope, workspace, `apiConnection` and network.
type VaultRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// `readAvailableConnectionProfiles({ userId, workspaceId })` for a personal
/// caller. A configuration error is Node's throw.
pub(crate) async fn available(
    native: &Native,
    user: &str,
    workspace: Option<&str>,
) -> Result<Vec<Profile>, Failure> {
    let mut out: Vec<Profile> = operator_profiles(native)
        .await
        .map_err(Failure::internal)?
        .into_iter()
        .filter(|p| can_use(p, user, workspace))
        .collect();
    // `vault.list(userId, { workspaceId })`.
    let rows: Vec<VaultRow> =
        sqlx::query_as(
            "SELECT name, scope::text, workspace_id::text, (metadata->'apiConnection')::text,
                    metadata->>'apiConnectionNetwork'
               FROM vault
              WHERE user_id = $1 AND is_active
                AND (scope = 'user' OR ($2::text IS NOT NULL AND scope = 'workspace' AND workspace_id::text = $2))
              ORDER BY created_at",
        )
        .bind(user)
        .bind(workspace)
        .fetch_all(&native.db)
        .await?;
    for (name, scope, ws, conn, network) in rows {
        let Some(mut c) = conn.and_then(|c| serde_json::from_str::<Value>(&c).ok()) else {
            continue;
        };
        // `apiConnectionSchema` has no network field: the row's metadata picks it.
        let Some(obj) = c.as_object_mut() else {
            continue;
        };
        let Some(id) = obj.remove("id") else { continue };
        if obj.contains_key("networkPolicy") || obj.contains_key("git") {
            continue;
        }
        obj.insert(
            "networkPolicy".into(),
            json!(if network.as_deref() == Some("operator") {
                "operator"
            } else {
                "public"
            }),
        );
        let Ok(mut http) = serde_json::from_value::<Http>(c) else {
            continue;
        };
        let Some(id) = id.as_str().filter(|i| id_ok(i)) else {
            continue;
        };
        if !http_ok(&mut http, true) {
            continue;
        }
        out.push(Profile {
            id: id.to_owned(),
            user_id: user.to_owned(),
            workspace_id: (scope == "workspace").then_some(ws).flatten(),
            credential: name,
            http: Some(http),
            stdio: vec![],
        });
    }
    let mut ids: Vec<&str> = out.iter().map(|p| p.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != out.len() {
        return Err(Failure::internal(
            "Connection name is configured more than once; choose a unique name in Secrets",
        ));
    }
    Ok(out)
}

/// One `connections__list` entry: the profile's approved origin and methods,
/// never a credential.
pub(crate) fn summary(p: &Profile) -> Option<Value> {
    let h = p.http.as_ref()?;
    let auth = match &h.auth {
        Auth::Login {} => "login",
        Auth::LoginToken(_) => "login-token",
        Auth::HeaderTemplate { .. } => "header-template",
        Auth::Bearer {} => "bearer",
        Auth::BasicToken {} => "basic-token",
        Auth::Basic { .. } => "basic",
        Auth::Header { .. } => "header",
    };
    let tls = match &h.tls {
        Some(Tls::Pinned { .. }) => "pinned",
        _ => "system",
    };
    Some(json!({
        "connection": p.id, "origin": h.origin, "pathPrefix": h.path_prefix,
        "methods": h.methods, "git": h.git, "tlsMode": tls, "authentication": auth,
    }))
}

/// `connectionFor`.
pub(crate) async fn connection_for(
    native: &Native,
    id: &str,
    user: &str,
    workspace: Option<&str>,
) -> Result<Profile, Failure> {
    available(native, user, workspace)
        .await?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| Failure::internal("Connection unavailable for this user/workspace. Open Secrets → Connect API for this token to approve a server, authentication, path and allowed requests; an administrator must configure internal servers."))
}

/// `connectionUrl`.
fn connection_url(h: &Http, path: &str) -> Result<url::Url, String> {
    if !path.starts_with('/') || path.starts_with("//") || path.contains(['\\', '\r', '\n', '\0']) {
        return Err("Use an origin-relative request path".into());
    }
    let base = url::Url::parse(&h.origin).map_err(|e| e.to_string())?;
    let url = base.join(path).map_err(|e| e.to_string())?;
    let prefix = h.path_prefix.strip_suffix('/').unwrap_or(&h.path_prefix);
    let decoded = octipus_tools::credential_redaction::decode_uri_component(url.path())
        .ok_or("Invalid request path")?;
    let lower = decoded.to_ascii_lowercase();
    if url.origin().ascii_serialization() != h.origin
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some_and(|f| !f.is_empty())
        || decoded.contains(['\\', '\0'])
        || decoded.split('/').any(|p| p == ".." || p == ".")
        || ["%2e", "%2f", "%5c", "%25"]
            .iter()
            .any(|e| lower.contains(e))
        || (!prefix.is_empty() && decoded != prefix && !decoded.starts_with(&format!("{prefix}/")))
    {
        return Err("Request is outside the configured connection path".into());
    }
    Ok(url)
}

// ─── Login-token sessions (credential-token-session.ts) ─────────────────────

#[derive(Clone)]
struct Session {
    access: String,
    refresh: Option<String>,
    expires_at: i64,
    secrets: Vec<String>,
    order: u64,
}

const MAX_SESSIONS: usize = 256;
static SESSIONS: LazyLock<Mutex<(u64, HashMap<String, Session>)>> =
    LazyLock::new(|| Mutex::new((0, HashMap::new())));

fn sessions() -> std::sync::MutexGuard<'static, (u64, HashMap<String, Session>)> {
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `invalidateLoginToken`.
fn invalidate(key: &str) {
    if let Some(s) = sessions().1.get_mut(key) {
        s.expires_at = 0;
    }
}

fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    // A failing system RNG leaves zeros; ring never fails on Linux.
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes);
    bytes.iter().fold(String::with_capacity(n * 2), |mut s, b| {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// `loginTokenSession`: a live session, or a refresh/login exchange.
// ponytail: concurrent first calls each exchange (Node shares one pending
// exchange per key); add a per-key OnceCell if a server rate-limits logins.
async fn token_session(
    key: &str,
    a: &TokenAuth,
    username: &str,
    password: &str,
    send: &Sender<'_>,
) -> Result<Session, String> {
    let current = sessions().1.get(key).cloned();
    if let Some(c) = current.as_ref().filter(|c| c.expires_at > super::now_ms()) {
        return Ok(c.clone());
    }
    let result = exchange(a, username, password, current.as_ref(), send).await;
    let mut guard = sessions();
    match result {
        Ok(mut s) => {
            guard.0 += 1;
            s.order = guard.0;
            guard.1.insert(key.to_owned(), s.clone());
            while guard.1.len() > MAX_SESSIONS {
                let Some(oldest) = guard
                    .1
                    .iter()
                    .min_by_key(|(_, v)| v.order)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                guard.1.remove(&oldest);
            }
            Ok(s)
        }
        Err(e) => {
            guard.1.remove(key);
            Err(e)
        }
    }
}

const WITHHELD: &str = "credentials and tokens withheld";

/// The token exchange of `loginTokenSession` (`exchange`).
#[allow(clippy::too_many_lines)] // one Node function, every token check
async fn exchange(
    a: &TokenAuth,
    username: &str,
    password: &str,
    current: Option<&Session>,
    send: &Sender<'_>,
) -> Result<Session, String> {
    let post = |path: String, body: Value| async move {
        let mut target = path;
        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("accept".to_owned(), "application/json".to_owned()),
        ];
        if let Some(c) = &a.csrf {
            let csrf = random_hex(24);
            headers.push((c.header.clone(), csrf.clone()));
            target = format!(
                "{target}?{}",
                serde_urlencoded::to_string([(&c.query, &csrf)]).unwrap_or_default()
            );
        }
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            send.send(
                &target,
                "POST",
                headers,
                Some(body.to_string().into_bytes()),
                true,
            ),
        )
        .await
        .map_err(|_| "Login request timed out".to_owned())??;
        let status = res.status().as_u16();
        if !res.status().is_success() {
            return Ok((status, Map::new()));
        }
        let text = read_bounded(res, 65_536)
            .await
            .map_err(|_| format!("Login token response is invalid or too large; {WITHHELD}"))?;
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(o)) => Ok((status, o)),
            _ => Err(format!(
                "Login token response is invalid or too large; {WITHHELD}"
            )),
        }
    };
    let mut result = None;
    let mut refreshed = false;
    if let (Some(rt), Some(path)) = (current.and_then(|c| c.refresh.as_ref()), &a.refresh_path) {
        let r = post(
            path.clone(),
            json!({ a.refresh_token_request_field.clone(): rt }),
        )
        .await?;
        if r.0 != 400 && r.0 != 401 {
            refreshed = (200..300).contains(&r.0);
            result = Some(r);
        }
    }
    let (status, data) = if let Some(r) = result {
        r
    } else {
        let mut body = Map::new();
        if let Some(l) = &a.language {
            body.insert("language".into(), json!(l));
        }
        body.insert(a.username_field.clone(), json!(username));
        body.insert(a.password_field.clone(), json!(password));
        post(a.login_path.clone(), Value::Object(body)).await?
    };
    if !(200..300).contains(&status) {
        return Err(format!(
            "Login token exchange failed (HTTP {status}); {WITHHELD}"
        ));
    }
    let access = match data.get(&a.access_token_field) {
        Some(Value::String(s))
            if !s.is_empty()
                && s.encode_utf16().count() <= 32_768
                && !s.chars().any(|c| !('!'..='~').contains(&c)) =>
        {
            s.clone()
        }
        _ => {
            return Err(format!(
                "Login token response has no valid access token; {WITHHELD}"
            ));
        }
    };
    let refresh = match data.get(&a.refresh_token_field) {
        None => None,
        Some(Value::String(s)) if !s.is_empty() && s.encode_utf16().count() <= 32_768 => {
            Some(s.clone())
        }
        Some(_) => {
            return Err(format!(
                "Login token response has an invalid refresh token; {WITHHELD}"
            ));
        }
    };
    let seconds = match data.get(&a.expires_in_field) {
        None => a.session_ttl_seconds,
        Some(Value::Number(n)) if n.as_f64().is_some_and(|d| d.is_finite() && d > 0.0) => {
            n.as_f64().unwrap_or(0.0).min(3600.0)
        }
        Some(_) => {
            return Err(format!(
                "Login token response has an invalid expiry; {WITHHELD}"
            ));
        }
    };
    let refresh = refresh.or_else(|| {
        refreshed
            .then(|| current.and_then(|c| c.refresh.clone()))
            .flatten()
    });
    let mut secrets: Vec<String> = current.map(|c| c.secrets.clone()).unwrap_or_default();
    let extra = data
        .iter()
        .filter(|(k, _)| k.to_ascii_lowercase().contains("token"))
        .filter_map(|(_, v)| v.as_str().map(str::to_owned));
    for s in std::iter::once(access.clone())
        .chain(refresh.clone())
        .chain(extra)
    {
        if !secrets.contains(&s) {
            secrets.push(s);
        }
    }
    let skip = secrets.len().saturating_sub(64);
    #[allow(clippy::cast_possible_truncation)]
    let expires_at = super::now_ms() + (seconds * 1000.0 - (seconds * 100.0).min(30_000.0)) as i64;
    Ok(Session {
        access,
        refresh,
        expires_at,
        secrets: secrets.split_off(skip),
        order: 0,
    })
}

// ─── Sending (authenticatedFetch's `send`, connection-tls.ts) ───────────────

/// A certificate verifier that trusts exactly one leaf (`CertificateAgent`):
/// the pin replaces CA checks; handshake signatures are still verified.
#[derive(Debug)]
struct Pin {
    sha256: Vec<u8>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use subtle::ConstantTimeEq as _;
        let actual = Sha256::digest(end_entity.as_ref());
        if actual.as_slice().ct_eq(&self.sha256).into() {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "Server certificate changed. Inspect and approve the new certificate in Secrets → Connect API before retrying.".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// How a profile's requests go out: pinned TLS, the SSRF guard (`public`),
/// or straight to the operator-approved origin. Never follows a redirect.
struct Sender<'a> {
    http: &'a Http,
}

impl Sender<'_> {
    /// One request to `path` (origin-relative, checked) or to an absolute `url`.
    async fn send(
        &self,
        path: &str,
        method: &str,
        mut headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
        auth_endpoint: bool,
    ) -> Result<reqwest::Response, String> {
        let url = if auth_endpoint {
            // The login/refresh request carries the profile's public headers.
            for (k, v) in self.http.headers.iter().flatten() {
                if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(k)) {
                    headers.push((k.clone(), v.as_str().unwrap_or_default().to_owned()));
                }
            }
            let (p, q) = path.split_once('?').unwrap_or((path, ""));
            let mut u = connection_url(self.http, p)?;
            if !q.is_empty() {
                u.set_query(Some(q));
            }
            u
        } else {
            url::Url::parse(path).map_err(|e| e.to_string())?
        };
        let public = self.http.network_policy == "public";
        if let Some(Tls::Pinned { certificate_sha256 }) = &self.http.tls {
            return self
                .pinned(&url, certificate_sha256, public, method, headers, body)
                .await;
        }
        if public {
            let req = octipus_models::ssrf::Request {
                method: method.to_owned(),
                headers,
                body,
            };
            return octipus_models::ssrf::fetch_guarded_response(
                url.as_str(),
                &req,
                0,
                &octipus_models::ssrf::system_resolve,
            )
            .await;
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| e.to_string())?;
        request(&client, &url, method, headers, body).await
    }

    async fn pinned(
        &self,
        url: &url::Url,
        fingerprint: &str,
        public: bool,
        method: &str,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Response, String> {
        if url.scheme() != "https" {
            return Err("Use an HTTPS origin without a path".into());
        }
        let sha256: Vec<u8> = (0..fingerprint.len())
            .step_by(2)
            .filter_map(|i| u8::from_str_radix(fingerprint.get(i..i + 2)?, 16).ok())
            .collect();
        if sha256.len() != 32 {
            return Err("Invalid certificate fingerprint".into());
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pin { sha256, provider }))
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let mut builder = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if public {
            // `publicAddress`: the vetted address the connection is pinned to.
            let addresses = octipus_models::ssrf::validate_external_url(
                url.as_str(),
                &octipus_models::ssrf::system_resolve,
            )
            .await
            .map_err(|_| "This connection only permits public destinations. An administrator must approve access to an internal server.".to_owned())?;
            if let (Some(host), Some(ip)) = (url.host_str(), addresses.first()) {
                builder = builder.resolve(host, std::net::SocketAddr::new(*ip, 0));
            }
        }
        let client = builder.build().map_err(|e| e.to_string())?;
        request(&client, url, method, headers, body).await
    }
}

async fn request(
    client: &reqwest::Client,
    url: &url::Url,
    method: &str,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
) -> Result<reqwest::Response, String> {
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut rb = client.request(method, url.clone());
    for (k, v) in headers {
        rb = rb.header(k, v);
    }
    if let Some(b) = body {
        rb = rb.body(b);
    }
    rb.send().await.map_err(|e| e.without_url().to_string())
}

/// `readBoundedResponse`: the whole body as UTF-8, or an error past `max` bytes.
pub(crate) async fn read_bounded(mut res: reqwest::Response, max: usize) -> Result<String, String> {
    let mut all = vec![];
    while let Some(c) = res.chunk().await.map_err(|e| e.without_url().to_string())? {
        all.extend_from_slice(&c);
        if all.len() > max {
            return Err("Connection response exceeded the supported size".into());
        }
    }
    Ok(String::from_utf8_lossy(&all).into_owned())
}

/// Who a connection request is made for: the caller's identity for
/// `principalCanUse`, and the vault tool and agent its ACL is judged for.
#[derive(Debug, Clone)]
pub(crate) struct Caller {
    pub(crate) user: String,
    pub(crate) workspace: Option<String>,
    pub(crate) tool: &'static str,
    pub(crate) agent: String,
    pub(crate) trusted_mcp_transport: bool,
}

/// The vault reads a connection needs (`getByNameAuthorized`,
/// `getLoginAuthorized`), in the profile's scope. Plaintext never leaves the
/// trusted runtime that calls these.
pub(crate) trait Secrets: Send + Sync {
    /// The active entry `name`, if the tool and agent ACL admit `c`.
    fn secret<'a>(
        &'a self,
        p: &'a Profile,
        c: &'a Caller,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>>;
    /// The profile's Login record bound to `origin`.
    fn login<'a>(
        &'a self,
        p: &'a Profile,
        c: &'a Caller,
        origin: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>>;
}

impl Secrets for Native {
    fn secret<'a>(
        &'a self,
        p: &'a Profile,
        c: &'a Caller,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let keys = self.vault_keys().await.map_err(|e| e.to_string())?;
            vault::get_by_name_authorized(
                &self.db,
                &keys,
                &c.user,
                p.workspace_id.as_deref(),
                name,
                c.tool,
                if c.trusted_mcp_transport {
                    vault::AgentAccess::TrustedMcpTransport
                } else {
                    vault::AgentAccess::Agent(&c.agent)
                },
            )
            .await
            .map_err(|e| e.to_string())
        })
    }

    fn login<'a>(
        &'a self,
        p: &'a Profile,
        c: &'a Caller,
        origin: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let keys = self.vault_keys().await.map_err(|e| e.to_string())?;
            vault::get_login_authorized(
                &self.db,
                &keys,
                &c.user,
                p.workspace_id.as_deref(),
                &p.credential,
                origin,
                c.tool,
                None,
            )
            .await
            .map_err(|e| e.to_string())
        })
    }
}

/// `resolveConnectionCredential` for `name` (the profile's own entry or a
/// companion one).
pub(crate) async fn resolve(
    vault: &dyn Secrets,
    p: &Profile,
    c: &Caller,
    name: &str,
) -> Result<String, String> {
    if !can_use(p, &c.user, c.workspace.as_deref()) {
        return Err("Connection access denied".into());
    }
    vault.secret(p, c, name).await?.ok_or_else(|| {
        "Connection credential unavailable, expired or denied by vault policy".to_owned()
    })
}

/// The companion entries an HTTP profile's authentication also reads.
fn companions(h: &Http) -> Vec<String> {
    match &h.auth {
        Auth::HeaderTemplate { template, .. } => template_references(template).unwrap_or_default(),
        Auth::Basic {
            username_credential: Some(c),
            ..
        } => vec![c.clone()],
        _ => vec![],
    }
}

/// An authenticated response with every credential variant used for it.
pub(crate) struct Authed {
    pub(crate) response: reqwest::Response,
    /// Mask these from anything derived from the response.
    pub(crate) secrets: Vec<String>,
    /// `credentialVersion`: changes when a resolved credential rotates.
    pub(crate) version: String,
}

/// Request headers only the connection sets.
const CONTROLLED: [&str; 8] = [
    "host",
    "authorization",
    "cookie",
    "proxy-authorization",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
];

/// `authenticatedFetch(p, caller, path, { method, headers, body }, tool)`:
/// one request bound to the profile's origin, path prefix, methods, network
/// and TLS policy. Never follows a redirect.
#[allow(clippy::too_many_lines)] // authenticatedFetch: every auth type and refusal
pub(crate) async fn authenticated(
    vault: &dyn Secrets,
    p: &Profile,
    c: &Caller,
    path: &str,
    method: &str,
    extra: Vec<(String, String)>,
    body: Option<Vec<u8>>,
) -> Result<Authed, String> {
    if !can_use(p, &c.user, c.workspace.as_deref()) {
        return Err("Connection access denied".into());
    }
    let h = p.http.as_ref().ok_or("Connection does not support HTTP")?;
    let mut url = connection_url(h, path)?;
    let token_auth = match &h.auth {
        Auth::LoginToken(a) => Some(a),
        _ => None,
    };
    if let Some(a) = token_auth {
        let canonical = octipus_tools::credential_redaction::decode_uri_component(url.path())
            .ok_or("Invalid request path")?
            .to_lowercase();
        if canonical.contains("//")
            || canonical.contains(|c: char| c == ';' || octipus_models::js::js_space(c))
        {
            return Err(
                "Use a canonical API path without duplicate slashes or path parameters".into(),
            );
        }
        for auth_path in [Some(&a.login_path), a.refresh_path.as_ref()]
            .into_iter()
            .flatten()
        {
            connection_url(h, auth_path)?;
            let ap = auth_path.to_lowercase();
            let ap = ap.trim_end_matches('/');
            if canonical.trim_end_matches('/') == ap || canonical.starts_with(&format!("{ap}.")) {
                return Err("Login and refresh endpoints are managed internally; request the protected API resource instead".into());
            }
        }
    }
    if !h.methods.iter().any(|m| m == method) {
        return Err("HTTP method is not allowed by this connection".into());
    }
    let login = if matches!(h.auth, Auth::Login {} | Auth::LoginToken(_)) {
        let origin = url.origin().ascii_serialization();
        let raw = vault.login(p, c, &origin).await?;
        let record = raw
            .and_then(|r| serde_json::from_str::<Value>(&r).ok())
            .filter(|r| r.get("origin").and_then(Value::as_str) == Some(origin.as_str()));
        let field = |r: &Value, k: &str| {
            r.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Some(
            record
                .and_then(|r| Some((field(&r, "username")?, field(&r, "password")?)))
                .ok_or("Login unavailable, expired, denied, or bound to a different domain")?,
        )
    } else {
        None
    };
    let template = match &h.auth {
        Auth::HeaderTemplate { name, template } => Some((name, template)),
        _ => None,
    };
    let references = match template {
        Some((_, t)) => {
            template_references(t).ok_or("Use a printable authentication header template")?
        }
        None => vec![],
    };
    if template.is_some() && !references.contains(&p.credential) {
        return Err("The header template must reference this connection’s vault entry".into());
    }
    let secret = match &login {
        Some((_, pw)) => pw.clone(),
        None => resolve(vault, p, c, &p.credential).await?,
    };
    let username = match (&login, &h.auth) {
        (Some((u, _)), _) => Some(u.clone()),
        (
            None,
            Auth::Basic {
                username_credential: Some(n),
                ..
            },
        ) => Some(resolve(vault, p, c, n).await?),
        _ => None,
    };
    if token_auth.is_none() && login.as_ref().is_some_and(|(u, _)| u.contains(':')) {
        return Err("This username cannot be used for HTTP Basic authentication".into());
    }
    let mut values: HashMap<String, String> = HashMap::new();
    for name in &references {
        let v = if *name == p.credential {
            secret.clone()
        } else {
            resolve(vault, p, c, name).await?
        };
        values.insert(name.clone(), v);
    }
    let composite = match template {
        Some((_, t)) => {
            let inner = &t[t.find('<').unwrap_or(0)..t.rfind('>').map_or(t.len(), |i| i + 1)];
            Some(
                render_template(inner, &values)
                    .ok_or("Authentication header credential unavailable")?,
            )
        }
        None => None,
    };
    let b64 = |s: String| base64::engine::general_purpose::STANDARD.encode(s);
    let (auth_name, mut auth_value) = match (&h.auth, &login) {
        (Auth::HeaderTemplate { name, template }, _) => (
            name.clone(),
            render_template(template, &values)
                .ok_or("Authentication header credential unavailable")?,
        ),
        (Auth::LoginToken(_), _) => ("Authorization".to_owned(), String::new()),
        (_, Some((u, pw))) => (
            "Authorization".to_owned(),
            format!("Basic {}", b64(format!("{u}:{pw}"))),
        ),
        (Auth::BasicToken {}, _) => (
            "Authorization".to_owned(),
            format!("Basic {}", b64(format!("{secret}:"))),
        ),
        (Auth::Basic { username: u, .. }, _) => {
            let u = u
                .clone()
                .or_else(|| username.clone())
                .unwrap_or_else(|| "undefined".into());
            (
                "Authorization".to_owned(),
                format!("Basic {}", b64(format!("{u}:{secret}"))),
            )
        }
        (Auth::Bearer {}, _) => ("Authorization".to_owned(), format!("Bearer {secret}")),
        (Auth::Header { name, prefix }, _) => (name.clone(), format!("{prefix}{secret}")),
        (Auth::Login {}, None) => {
            return Err("Saved logins must be resolved by their domain-bound consumer".into());
        }
    };
    if unprintable(&auth_value) {
        return Err("Invalid connection authentication".into());
    }
    if extra.iter().any(|(n, _)| {
        CONTROLLED
            .iter()
            .chain(std::iter::once(&auth_name.as_str()))
            .any(|k| n.eq_ignore_ascii_case(k))
    }) {
        return Err("Authentication and routing headers are controlled by the connection".into());
    }
    let mut headers = extra;
    for (name, value) in h.headers.iter().flatten() {
        let value = value.as_str().unwrap_or_default();
        if name.eq_ignore_ascii_case(&auth_name)
            || headers
                .iter()
                .any(|(n, v)| n.eq_ignore_ascii_case(name) && v != value.trim())
        {
            return Err("Configured public headers cannot be overridden".into());
        }
        headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        headers.push((name.clone(), value.to_owned()));
    }
    let sender = Sender { http: h };
    let mut token_secrets: Vec<String> = vec![];
    let token_key = token_auth.map(|_| {
        super::super::plugin_host::sha256_hex(
            &json!([
                p.id,
                h.origin,
                p.credential,
                p.workspace_id,
                c.tool,
                c.agent,
                secret,
                username
            ])
            .to_string(),
        )
    });
    if let (Some(a), Some((u, pw)), Some(key)) = (token_auth, &login, &token_key) {
        if let Some(c) = &a.csrf
            && (headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(&c.header))
                || url.query_pairs().any(|(k, _)| k == c.query.as_str()))
        {
            return Err("CSRF headers and query fields are managed by the Login connection".into());
        }
        let session = token_session(key, a, u, pw, &sender).await?;
        token_secrets.extend(session.secrets);
        auth_value = format!("Bearer {}", session.access);
        if let Some(c) = &a.csrf {
            let csrf = random_hex(24);
            url.query_pairs_mut().append_pair(&c.query, &csrf);
            headers.push((c.header.clone(), csrf));
        }
    }
    headers.push((auth_name, auth_value.clone()));
    let response = sender
        .send(url.as_str(), method, headers, body, false)
        .await
        .map_err(|_| "Authenticated connection request failed (network, TLS, cancellation or timeout); credentials withheld".to_owned())?;
    if let (Some(key), 401) = (&token_key, response.status().as_u16()) {
        invalidate(key);
    }
    let version = super::super::plugin_host::sha256_hex(
        &json!([
            secret,
            username,
            references.iter().map(|n| &values[n]).collect::<Vec<_>>()
        ])
        .to_string(),
    );
    let mut secrets = vec![secret];
    secrets.extend(username);
    secrets.push(auth_value.clone());
    secrets.push(
        auth_value
            .strip_prefix("Basic ")
            .unwrap_or(&auth_value)
            .to_owned(),
    );
    secrets.extend(values.into_values());
    secrets.extend(composite);
    secrets.extend(token_secrets);
    Ok(Authed {
        response,
        secrets,
        version,
    })
}

/// `authenticatedFetch(p, caller, path, { method: 'GET' })` then the
/// `pluginConnectionGet` read: `{ status, ok, body }` with every credential
/// variant masked. Any error is the caller's `connection_failed`.
pub(super) async fn get(
    native: &Native,
    p: &Profile,
    user: &str,
    workspace: Option<&str>,
    path: &str,
) -> Result<Value, String> {
    let caller = Caller {
        user: user.to_owned(),
        workspace: workspace.map(str::to_owned),
        tool: "connections",
        agent: String::new(),
        trusted_mcp_transport: false,
    };
    let Authed {
        response, secrets, ..
    } = authenticated(native, p, &caller, path, "GET", vec![], None).await?;
    let status = response.status().as_u16();
    let json_body = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.contains("application/json"));
    let text = read_bounded(response, 1024 * 1024).await?;
    let body = if json_body {
        serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
    } else {
        Value::String(text)
    };
    let out = json!({ "status": status, "ok": (200..300).contains(&status), "body": body });
    Ok(octipus_tools::credential_redaction::redact_credential_data(
        &out, &secrets,
    ))
}

#[cfg(test)]
mod unit {
    use super::*;

    fn http(v: Value) -> Option<Http> {
        let mut h: Http = serde_json::from_value(v).ok()?;
        http_ok(&mut h, true).then_some(h)
    }

    #[test]
    fn api_connection_schema_matches_node() {
        let ok = json!({"origin":"https://api.example.com","auth":{"type":"bearer"},"methods":["GET"],"pathPrefix":"/api","networkPolicy":"public"});
        assert!(http(ok.clone()).is_some());
        let with = |k: &str, v: Value| {
            let mut o = ok.clone();
            o[k] = v;
            http(o)
        };
        assert!(with("origin", json!("https://api.example.com/x")).is_none());
        assert!(with("origin", json!("http://api.example.com")).is_none());
        assert!(with("allowInsecureHttp", json!(true)).is_some());
        assert!(with("methods", json!([])).is_none());
        assert!(with("methods", json!(["TRACE"])).is_none());
        assert!(with("pathPrefix", json!("/a/../b")).is_none());
        assert!(with("auth", json!({"type":"bearer","x":1})).is_none());
        assert!(with("auth", json!({"type":"basic"})).is_none());
        assert!(with("auth", json!({"type":"basic","username":"u"})).is_some());
        assert!(with("auth", json!({"type":"header","name":"Cookie"})).is_none());
        assert!(
            with(
                "auth",
                json!({"type":"header","name":"X-Key","prefix":"k "})
            )
            .is_some()
        );
        assert!(
            with(
                "auth",
                json!({"type":"header-template","name":"X-A","template":"Id=<A>;S=<B>"})
            )
            .is_some()
        );
        assert!(
            with(
                "auth",
                json!({"type":"header-template","name":"X-A","template":"<A><A>"})
            )
            .is_none()
        );
        assert!(
            with(
                "auth",
                json!({"type":"login-token","loginPath":"/api/login"})
            )
            .is_some()
        );
        assert!(with("auth", json!({"type":"login-token","loginPath":"/login"})).is_none());
        assert!(with("headers", json!({"X-Api-Key":"x"})).is_none());
        assert!(with("headers", json!({"X-Tenant":"acme"})).is_some());
        assert!(
            with(
                "tls",
                json!({"mode":"pinned","certificateSha256":"AB".repeat(32)})
            )
            .is_some()
        );
        assert!(with("tls", json!({"mode":"pinned","certificateSha256":"ab"})).is_none());
    }

    #[test]
    fn connection_url_stays_inside_origin_and_prefix() {
        let h = http(json!({"origin":"https://api.example.com","auth":{"type":"bearer"},"methods":["GET"],"pathPrefix":"/api/"})).unwrap();
        assert_eq!(
            connection_url(&h, "/api/v1?x=1").unwrap().as_str(),
            "https://api.example.com/api/v1?x=1"
        );
        assert!(connection_url(&h, "/api").is_ok());
        for bad in [
            "/apix",
            "//evil.com/api",
            "/api/%2e%2e/x",
            "/api/../x",
            "api/x",
            "/api/x#f",
            "/api/%zz",
        ] {
            assert!(connection_url(&h, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn header_templates_need_two_distinct_references() {
        assert_eq!(
            template_references("Id=<A>;S=<B c>").unwrap(),
            vec!["A", "B c"]
        );
        assert!(template_references("<A>").is_none());
        assert!(template_references("<A>=<B>=<C>").is_none());
        assert!(template_references("<A>>x<B>").is_none());
        assert!(template_references("${x}<A><B>").is_none());
        let mut v = HashMap::new();
        v.insert("A".to_owned(), "1".to_owned());
        v.insert("B".to_owned(), "2".to_owned());
        assert_eq!(render_template("Id=<A>;S=<B>", &v).unwrap(), "Id=1;S=2");
    }
}
