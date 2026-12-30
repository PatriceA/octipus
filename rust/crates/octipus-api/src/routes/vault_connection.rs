//! The owner's API connection settings of a vault entry
//! (src/shared/api-connection.ts, src/db/repositories/vault-api-connection.ts)
//! and the certificate inspection before pinning one
//! (src/security/connection-tls.ts `inspectConnectionCertificate`).
//!
//! [`parse`] is `apiConnectionSchema.safeParse` with zod 4's issue rules, so a
//! refusal names the same fields (`apiConnectionValidationMessage`): a type,
//! literal or unknown-key issue aborts the refinements of its object, a format
//! or length issue does not; non-custom issues are named by their top-level
//! field, custom ones by their message, duplicates once.

use serde_json::{Map, Value};

const LABELS: [(&str, &str); 8] = [
    ("id", "Connection name"),
    ("origin", "Server origin"),
    ("pathPrefix", "Allowed path prefix"),
    ("auth", "Authentication"),
    ("headers", "Public request headers"),
    ("tls", "TLS certificate trust"),
    ("methods", "Allowed requests"),
    ("allowInsecureHttp", "Unencrypted HTTP"),
];
const DEFAULT_CUSTOM: &str = "Invalid input";

/// One object's issues: the messages and whether one aborts its checks.
#[derive(Default)]
struct Issues {
    list: Vec<String>,
    aborted: bool,
}

impl Issues {
    /// A non-custom issue under top-level field `top` (`None`: the root).
    fn field(&mut self, top: Option<&str>, abort: bool) {
        let label = top
            .and_then(|t| LABELS.iter().find(|(k, _)| *k == t))
            .map_or("Connection settings", |(_, l)| l);
        self.list
            .push(format!("{label}: invalid or unsupported value"));
        self.aborted |= abort;
    }
    fn custom(&mut self, message: &str) {
        self.list.push(message.to_owned());
    }
    fn merge(&mut self, other: Self) {
        self.list.extend(other.list);
        self.aborted |= other.aborted;
    }
}

fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&b))
}

fn utf16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `z.string()` plus format/length checks (`checks` false = a check failed).
fn string<'a>(
    v: Option<&'a Value>,
    top: &str,
    i: &mut Issues,
    checks: &[&dyn Fn(&str) -> bool],
) -> Option<&'a str> {
    if let Some(Value::String(s)) = v {
        for check in checks {
            if !check(s) {
                i.field(Some(top), false);
            }
        }
        Some(s)
    } else {
        i.field(Some(top), true);
        None
    }
}

/// An optional member: `undefined` is absent; JSON `null` is a type issue.
fn present<'a>(o: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    o.get(key)
}

/// Unknown members of a strict object.
fn strict(o: &Map<String, Value>, known: &[&str], top: Option<&str>, i: &mut Issues) {
    if o.keys().any(|k| !known.contains(&k.as_str())) {
        i.field(top, true);
    }
}

/// `field` of login-token-auth.ts (regex, then the reserved-name refine).
fn field(
    o: &Map<String, Value>,
    key: &str,
    default: &str,
    i: &mut Issues,
    out: &mut Map<String, Value>,
) {
    let regex = |s: &str| {
        let b = s.as_bytes();
        (1..=80).contains(&b.len())
            && (b[0].is_ascii_alphabetic() || b[0] == b'_')
            && b[1..]
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
    };
    match present(o, key) {
        None => {
            out.insert(key.into(), Value::String(default.into()));
        }
        v => {
            let mut sub = Issues::default();
            if let Some(s) = string(v, "auth", &mut sub, &[&regex]) {
                if ["__proto__", "prototype", "constructor"].contains(&s) {
                    sub.custom(DEFAULT_CUSTOM);
                }
                out.insert(key.into(), Value::String(s.into()));
            }
            i.merge(sub);
        }
    }
}

/// `endpoint` of login-token-auth.ts.
fn endpoint(v: Option<&Value>, i: &mut Issues) -> Option<String> {
    let min = |s: &str| utf16(s) >= 1;
    let max = |s: &str| utf16(s) <= 1000;
    let regex = |s: &str| {
        s.starts_with('/')
            && !s.starts_with("//")
            && s.len() > 1
            && s[1..]
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_/-".contains(&c))
    };
    let s = string(v, "auth", i, &[&min, &max, &regex])?;
    if s.contains("//") || s.split('/').any(|p| p == "." || p == "..") {
        i.custom(DEFAULT_CUSTOM);
    }
    Some(s.to_owned())
}

/// `loginTokenAuthSchema`.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // one zod schema, field by field
fn login_token(o: &Map<String, Value>, i: &mut Issues) -> Map<String, Value> {
    let mut sub = Issues::default();
    let mut out = Map::new();
    out.insert("type".into(), "login-token".into());
    if let Some(p) = endpoint(o.get("loginPath"), &mut sub) {
        out.insert("loginPath".into(), p.into());
    }
    if let Some(v) = present(o, "refreshPath")
        && let Some(p) = endpoint(Some(v), &mut sub)
    {
        out.insert("refreshPath".into(), p.into());
    }
    field(o, "usernameField", "username", &mut sub, &mut out);
    field(o, "passwordField", "password", &mut sub, &mut out);
    if let Some(v) = present(o, "language") {
        let re = |s: &str| {
            (2..=20).contains(&s.len())
                && s.bytes()
                    .all(|c| c.is_ascii_alphabetic() || c == b'_' || c == b'-')
        };
        if let Some(s) = string(Some(v), "auth", &mut sub, &[&re]) {
            out.insert("language".into(), s.into());
        }
    }
    field(o, "accessTokenField", "access_token", &mut sub, &mut out);
    field(o, "refreshTokenField", "refresh_token", &mut sub, &mut out);
    field(o, "expiresInField", "expires_in", &mut sub, &mut out);
    field(
        o,
        "refreshTokenRequestField",
        "refreshToken",
        &mut sub,
        &mut out,
    );
    match present(o, "sessionTtlSeconds") {
        None => {
            out.insert("sessionTtlSeconds".into(), 240.into());
        }
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.fract() != 0.0 || !f.is_finite() {
                sub.field(Some("auth"), false);
            }
            if f < 15.0 {
                sub.field(Some("auth"), false);
            }
            if f > 3600.0 {
                sub.field(Some("auth"), false);
            }
            out.insert("sessionTtlSeconds".into(), Value::Number(n.clone()));
        }
        Some(_) => sub.field(Some("auth"), true),
    }
    if let Some(v) = present(o, "csrf") {
        match v {
            Value::Object(c) => {
                let mut cs = Issues::default();
                let mut co = Map::new();
                field(c, "query", "\u{0}", &mut cs, &mut co);
                if c.get("query").is_none() {
                    // Required: `field` filled a placeholder default.
                    co.remove("query");
                    cs.field(Some("auth"), true);
                }
                let max = |s: &str| utf16(s) <= 100;
                if let Some(h) = string(c.get("header"), "auth", &mut cs, &[&token, &max]) {
                    let l = h.to_ascii_lowercase();
                    if !l.starts_with("x-")
                        || [
                            "authorization",
                            "cookie",
                            "host",
                            "apikey",
                            "api-key",
                            "api_key",
                        ]
                        .iter()
                        .any(|w| l.contains(w))
                    {
                        cs.custom(DEFAULT_CUSTOM);
                    }
                    co.insert("header".into(), h.into());
                }
                strict(c, &["query", "header"], Some("auth"), &mut cs);
                sub.merge(cs);
                out.insert("csrf".into(), Value::Object(co));
            }
            _ => sub.field(Some("auth"), true),
        }
    }
    strict(
        o,
        &[
            "type",
            "loginPath",
            "refreshPath",
            "usernameField",
            "passwordField",
            "language",
            "accessTokenField",
            "refreshTokenField",
            "expiresInField",
            "refreshTokenRequestField",
            "sessionTtlSeconds",
            "csrf",
        ],
        Some("auth"),
        &mut sub,
    );
    if !sub.aborted {
        let s = |k: &str| out.get(k).and_then(Value::as_str);
        let (user, pass) = (s("usernameField"), s("passwordField"));
        if user == pass
            || ([user, pass].contains(&Some("language")) && out.contains_key("language"))
        {
            sub.custom("Login body field names must be distinct");
        }
        if s("refreshPath") == s("loginPath") {
            sub.custom("Login and refresh paths must differ");
        }
        let (a, r, e) = (
            s("accessTokenField"),
            s("refreshTokenField"),
            s("expiresInField"),
        );
        if a == r || a == e || r == e {
            sub.custom("Token response field names must be distinct");
        }
    }
    i.merge(sub);
    out
}

/// `headerTemplateReferences`, `None` where Node throws.
pub(crate) fn template_references(template: &str) -> Option<Vec<String>> {
    if template.contains("{{")
        || template.contains("${")
        || utf16(template) > 2000
        || template.chars().any(|c| !(' '..='~').contains(&c))
    {
        return None;
    }
    let mut refs = vec![];
    let mut rest = String::new();
    let mut tail = template;
    while let Some(start) = tail.find('<') {
        rest.push_str(&tail[..start]);
        let after = &tail[start + 1..];
        match after.find(['<', '>']) {
            Some(len) if len > 0 && after.as_bytes()[len] == b'>' => {
                refs.push(after[..len].to_owned());
                tail = &after[len + 1..];
            }
            _ => {
                rest.push('<');
                tail = after;
            }
        }
    }
    rest.push_str(tail);
    let ok = |n: &String| {
        (1..=128).contains(&n.len())
            && n.trim() == n
            && n.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_ .-".contains(&c))
    };
    (refs.len() == 2 && refs[0] != refs[1] && refs.iter().all(ok) && !rest.contains(['<', '>']))
        .then_some(refs)
}

/// `connectionAuthSchema`.
fn auth(v: Option<&Value>, i: &mut Issues) -> Option<Map<String, Value>> {
    let Some(Value::Object(o)) = v else {
        i.field(Some("auth"), true);
        return None;
    };
    let kind = o.get("type").and_then(Value::as_str);
    let mut sub = Issues::default();
    let only = |known: &[&str], sub: &mut Issues| strict(o, known, Some("auth"), sub);
    let mut out = Map::new();
    match kind {
        Some(t @ ("login" | "bearer" | "basic-token")) => {
            only(&["type"], &mut sub);
            out.insert("type".into(), t.into());
        }
        Some("login-token") => out = login_token(o, &mut sub),
        Some("header-template") => {
            out.insert("type".into(), "header-template".into());
            if let Some(n) = string(o.get("name"), "auth", &mut sub, &[&token]) {
                out.insert("name".into(), n.into());
            }
            let max = |s: &str| utf16(s) <= 2000;
            let template = string(o.get("template"), "auth", &mut sub, &[&max]);
            if let Some(t) = template {
                out.insert("template".into(), t.into());
            }
            only(&["type", "name", "template"], &mut sub);
            if !sub.aborted && template.is_some_and(|t| template_references(t).is_none()) {
                sub.custom("Use exactly two named vault references, for example Prefix=<ENTRY_ID>=<ENTRY_SECRET>");
            }
        }
        Some("basic") => {
            out.insert("type".into(), "basic".into());
            let min = |s: &str| utf16(s) >= 1;
            let mut set = 0;
            for key in ["username", "usernameCredential"] {
                if let Some(v) = present(o, key)
                    && let Some(s) = string(Some(v), "auth", &mut sub, &[&min])
                {
                    set += usize::from(!s.is_empty());
                    out.insert(key.into(), s.into());
                }
            }
            only(&["type", "username", "usernameCredential"], &mut sub);
            if !sub.aborted && set != 1 {
                sub.custom(DEFAULT_CUSTOM);
            }
        }
        Some("header") => {
            out.insert("type".into(), "header".into());
            if let Some(n) = string(o.get("name"), "auth", &mut sub, &[&token]) {
                out.insert("name".into(), n.into());
            }
            match present(o, "prefix") {
                None => {
                    out.insert("prefix".into(), "".into());
                }
                v => {
                    if let Some(p) = string(v, "auth", &mut sub, &[]) {
                        out.insert("prefix".into(), p.into());
                    }
                }
            }
            only(&["type", "name", "prefix"], &mut sub);
        }
        _ => {
            i.field(Some("auth"), true);
            return None;
        }
    }
    let ok = sub.list.is_empty();
    i.merge(sub);
    ok.then_some(out)
}

/// `publicConnectionHeadersSchema`.
fn headers(v: &Value, i: &mut Issues) -> Option<Map<String, Value>> {
    let Value::Object(h) = v else {
        i.field(Some("headers"), true);
        return None;
    };
    let mut sub = Issues::default();
    for (k, v) in h {
        if !token(k) {
            sub.field(Some("headers"), true);
            continue;
        }
        let max = |s: &str| utf16(s) <= 2000;
        let printable = |s: &str| s.chars().all(|c| (' '..='~').contains(&c));
        string(Some(v), "headers", &mut sub, &[&max, &printable]);
    }
    if !sub.aborted {
        let names: Vec<String> = h.keys().map(|k| k.to_ascii_lowercase()).collect();
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        if names.len() > 16 || unique.len() != names.len() {
            sub.custom("Use at most 16 unique public headers");
        }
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
                || ["key", "token", "secret"].iter().any(|w| {
                    n == *w || n.ends_with(&format!("-{w}")) || n.ends_with(&format!("_{w}"))
                })
                || matches!(n, "apikey" | "api-key" | "api_key")
        };
        if names.iter().any(|n| forbidden(n)) {
            sub.custom("Put authentication in the Authentication fields; request routing headers are not allowed here");
        }
    }
    let ok = sub.list.is_empty();
    i.merge(sub);
    ok.then(|| h.clone())
}

/// `connectionTlsSchema`.
fn tls(v: &Value, i: &mut Issues) -> Option<Map<String, Value>> {
    let Value::Object(o) = v else {
        i.field(Some("tls"), true);
        return None;
    };
    let mut sub = Issues::default();
    let mut out = Map::new();
    match o.get("mode").and_then(Value::as_str) {
        Some("system") => {
            strict(o, &["mode"], Some("tls"), &mut sub);
            out.insert("mode".into(), "system".into());
        }
        Some("pinned") => {
            out.insert("mode".into(), "pinned".into());
            let hex = |s: &str| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit());
            if let Some(s) = string(o.get("certificateSha256"), "tls", &mut sub, &[&hex]) {
                let s = if hex(s) {
                    s.to_ascii_lowercase()
                } else {
                    s.to_owned()
                };
                out.insert("certificateSha256".into(), s.into());
            }
            strict(o, &["mode", "certificateSha256"], Some("tls"), &mut sub);
        }
        _ => {
            i.field(Some("tls"), true);
            return None;
        }
    }
    let ok = sub.list.is_empty();
    i.merge(sub);
    ok.then_some(out)
}

/// `apiConnectionSchema.safeParse(input)`: the parsed settings (defaults
/// applied), or `apiConnectionValidationMessage` of the refusal.
pub(crate) fn parse(input: &Value) -> Result<Value, String> {
    let mut i = Issues::default();
    let Value::Object(o) = input else {
        i.field(None, true);
        return Err(message(i));
    };
    let mut out = Map::new();
    let id_re = |s: &str| {
        (1..=80).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if let Some(id) = string(o.get("id"), "id", &mut i, &[&id_re]) {
        out.insert("id".into(), id.into());
    }
    let url_ok = |s: &str| url::Url::parse(s.trim()).is_ok();
    let origin = string(o.get("origin"), "origin", &mut i, &[&url_ok]);
    if let Some(s) = origin {
        out.insert("origin".into(), s.into());
    }
    let prefix = match present(o, "pathPrefix") {
        None => Some("/"),
        v => string(v, "pathPrefix", &mut i, &[&|s: &str| s.starts_with('/')]),
    };
    if let Some(p) = prefix {
        out.insert("pathPrefix".into(), p.into());
    }
    let auth = auth(o.get("auth"), &mut i);
    if let Some(a) = &auth {
        out.insert("auth".into(), Value::Object(a.clone()));
    }
    if let Some(v) = present(o, "headers")
        && let Some(h) = headers(v, &mut i)
    {
        out.insert("headers".into(), Value::Object(h));
    }
    if let Some(v) = present(o, "tls")
        && let Some(t) = tls(v, &mut i)
    {
        out.insert("tls".into(), Value::Object(t));
    }
    match o.get("methods") {
        Some(Value::Array(list)) => {
            const METHODS: [&str; 6] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"];
            for m in list {
                if !m.as_str().is_some_and(|m| METHODS.contains(&m)) {
                    i.field(Some("methods"), true);
                }
            }
            if list.is_empty() {
                i.field(Some("methods"), false);
            }
            out.insert("methods".into(), Value::Array(list.clone()));
        }
        _ => i.field(Some("methods"), true),
    }
    let insecure = match present(o, "allowInsecureHttp") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            i.field(Some("allowInsecureHttp"), true);
            false
        }
    };
    out.insert("allowInsecureHttp".into(), insecure.into());
    strict(
        o,
        &[
            "id",
            "origin",
            "pathPrefix",
            "auth",
            "headers",
            "tls",
            "methods",
            "allowInsecureHttp",
        ],
        None,
        &mut i,
    );
    if !i.aborted {
        refine(&out, &mut i);
    }
    if i.list.is_empty() {
        Ok(Value::Object(out))
    } else {
        Err(message(i))
    }
}

/// The `superRefine` of `apiConnectionSchema`.
fn refine(c: &Map<String, Value>, i: &mut Issues) {
    let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or_default();
    let Ok(u) = url::Url::parse(s("origin")) else {
        i.custom("Use a valid service origin");
        return;
    };
    let insecure = c.get("allowInsecureHttp").and_then(Value::as_bool) == Some(true);
    if u.origin().ascii_serialization() != s("origin")
        || !["https", "http"].contains(&u.scheme())
        || !u.username().is_empty()
        || u.password().is_some()
        || (u.scheme() == "http" && !insecure)
    {
        i.custom("Use an HTTPS origin without a path, or explicitly allow unencrypted HTTP");
    }
    let prefix = s("pathPrefix");
    if prefix.contains(['\\', '?', '#', '%', '\0', '\r', '\n'])
        || prefix.split('/').any(|p| p == ".." || p == ".")
    {
        i.custom("Use a plain API path prefix, such as /api");
    }
    let auth = c.get("auth").and_then(Value::as_object);
    let kind = auth.and_then(|a| a.get("type")).and_then(Value::as_str);
    let name = auth.and_then(|a| a.get("name")).and_then(Value::as_str);
    let header_auth = matches!(kind, Some("header" | "header-template"));
    if header_auth
        && name.is_some_and(|n| {
            [
                "host",
                "cookie",
                "content-length",
                "transfer-encoding",
                "connection",
                "upgrade",
                "proxy-authorization",
            ]
            .contains(&n.to_ascii_lowercase().as_str())
        })
    {
        i.custom("This header cannot carry credentials");
    }
    if kind == Some("login-token")
        && let Some(a) = auth
    {
        let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
        for key in ["loginPath", "refreshPath"] {
            if let Some(path) = a.get(key).and_then(Value::as_str).filter(|p| !p.is_empty())
                && !prefix.is_empty()
                && path != prefix
                && !path.starts_with(&format!("{prefix}/"))
            {
                i.custom("Login and refresh endpoints must stay inside the approved path prefix");
            }
        }
    }
    let pinned = c
        .get("tls")
        .and_then(|t| t.get("mode"))
        .and_then(Value::as_str)
        == Some("pinned");
    if pinned && u.scheme() != "https" {
        i.custom("Certificate trust requires an HTTPS origin");
    }
    if header_auth
        && let Some(n) = name
        && c.get("headers")
            .and_then(Value::as_object)
            .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case(n)))
    {
        i.custom("The authentication header cannot also be a public header");
    }
}

/// `apiConnectionValidationMessage`: distinct messages, in order.
fn message(i: Issues) -> String {
    let mut seen: Vec<String> = vec![];
    for m in i.list {
        if !seen.contains(&m) {
            seen.push(m);
        }
    }
    seen.join("; ")
}

// ── saving (saveVaultApiConnection) ─────────────────────────────────────

/// `VaultConnectionError` and the route's other refusals.
pub(crate) enum SaveError {
    NotFound,
    Duplicate,
    NotPublic,
    LoginDomain,
    HeaderReference,
    /// `ToolPolicyRefusalError` of `assertNoCredentialTemplates`.
    Template,
    /// Anything else (the route's 503).
    Unavailable(String),
}

impl From<sqlx::Error> for SaveError {
    fn from(e: sqlx::Error) -> Self {
        Self::Unavailable(e.to_string())
    }
}

impl SaveError {
    /// The route's answer: status and `error`.
    pub(crate) fn answer(&self) -> (axum::http::StatusCode, &'static str) {
        use axum::http::StatusCode as S;
        match self {
            Self::NotFound => (S::NOT_FOUND, "Secret not found in this workspace"),
            Self::Duplicate => (
                S::CONFLICT,
                "Connection name is already in use; choose another name",
            ),
            Self::HeaderReference => (
                S::BAD_REQUEST,
                "The header template must reference this vault entry",
            ),
            Self::LoginDomain => (
                S::BAD_REQUEST,
                "Use the login’s saved domain and Login authentication",
            ),
            Self::NotPublic => (
                S::FORBIDDEN,
                "This origin is not a verified public destination. Check the server address; an administrator must configure access to internal servers.",
            ),
            Self::Template => (
                S::BAD_REQUEST,
                "Use connection settings only; secret values and templates are not allowed.",
            ),
            Self::Unavailable(_) => (
                S::SERVICE_UNAVAILABLE,
                "API connection settings could not be saved. Please try again or check the server connection configuration.",
            ),
        }
    }
}

/// The owner's active row of `$1` (user `$2`, workspace `$3`).
const OWNED: &str = "id = $1::uuid AND user_id = $2 AND is_active
    AND (scope = 'user' OR ($3::uuid IS NOT NULL AND scope = 'workspace' AND workspace_id = $3::uuid))";

/// `{ tls, ...rest }` without `tls`.
fn without_tls(v: &Value) -> Value {
    let mut v = v.clone();
    if let Value::Object(o) = &mut v {
        o.remove("tls");
    }
    v
}

/// `saveVaultApiConnection(user, id, workspaceId, config, { allowPrivateOrigins })`:
/// owner-only; neither the request nor the answer carries a credential value.
pub(crate) async fn save(
    native: &crate::pipeline::Native,
    user: &str,
    id: &str,
    workspace: Option<&str>,
    config: Option<&Value>,
    allow_private: bool,
) -> Result<(), SaveError> {
    check_profile(native, user, config).await?;
    let db = &native.db;
    let mut tx = db.begin().await?;
    let details = save_in(&mut tx, user, id, workspace, config, allow_private).await?;
    tx.commit().await?;
    super::vault::audit(db, user, "credential_updated", id, Some(details))
        .await
        .map_err(|e| SaveError::Unavailable(e.to_string()))
}

pub(crate) async fn check_profile(
    native: &crate::pipeline::Native,
    user: &str,
    config: Option<&Value>,
) -> Result<(), SaveError> {
    if octipus_artifacts::repository::assert_no_credential_templates([], config).is_err() {
        return Err(SaveError::Template);
    }
    let profiles = super::plugin_host::credential_connections::operator_profiles(native)
        .await
        .map_err(SaveError::Unavailable)?;
    let conn_id = config.and_then(|c| c.get("id")).and_then(Value::as_str);
    if let Some(cid) = conn_id
        && profiles.iter().any(|p| p.user_id == user && p.id == cid)
    {
        return Err(SaveError::Duplicate);
    }
    Ok(())
}

/// Apply validated settings within the caller's vault transaction. Return audit metadata only.
#[allow(clippy::too_many_lines)]
pub(crate) async fn save_in(
    tx: &mut sqlx::PgConnection,
    user: &str,
    id: &str,
    workspace: Option<&str>,
    config: Option<&Value>,
    allow_private: bool,
) -> Result<Value, SaveError> {
    let conn_id = config.and_then(|c| c.get("id")).and_then(Value::as_str);
    let lock = |key: String| sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))").bind(key);
    lock(format!("vault-api-secret:{user}:{id}"))
        .execute(&mut *tx)
        .await?;
    if let Some(cid) = conn_id {
        lock(format!("vault-api-name:{user}:{cid}"))
            .execute(&mut *tx)
            .await?;
    }
    let entry: Option<(String, Option<String>, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            // `FOR UPDATE`: a Login domain change (`save_login`) waits, or is
            // waited for, so neither writes over the other's metadata.
            "SELECT credential_type::text, metadata::text, name FROM vault WHERE {OWNED} LIMIT 1 FOR UPDATE"
        )))
        .bind(id)
        .bind(user)
        .bind(workspace)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((kind, metadata, name)) = entry else {
        return Err(SaveError::NotFound);
    };
    let metadata: Value = metadata
        .and_then(|m| serde_json::from_str(&m).ok())
        .unwrap_or(Value::Null);
    let auth = config.and_then(|c| c.get("auth"));
    let auth_type = auth.and_then(|a| a.get("type")).and_then(Value::as_str);
    if auth_type == Some("header-template")
        && !auth
            .and_then(|a| a.get("template"))
            .and_then(Value::as_str)
            .and_then(template_references)
            .is_some_and(|r| r.contains(&name))
    {
        return Err(SaveError::HeaderReference);
    }
    let login_auth = matches!(auth_type, Some("login" | "login-token"));
    if let Some(c) = config {
        let login_origin = metadata.pointer("/login/origin");
        if (kind == "login" && (!login_auth || c.get("origin") != login_origin))
            || (kind != "login" && login_auth)
        {
            return Err(SaveError::LoginDomain);
        }
    }
    let mut policy = "public";
    if let Some(c) = config {
        let previous = metadata.get("apiConnection").and_then(|p| parse(p).ok());
        let retained = metadata.get("apiConnectionNetwork").and_then(Value::as_str)
            == Some("operator")
            && previous.is_some_and(|p| without_tls(&p) == without_tls(c));
        policy = if allow_private || retained {
            "operator"
        } else {
            "public"
        };
        let origin = c.get("origin").and_then(Value::as_str).unwrap_or_default();
        if policy == "public"
            && octipus_models::ssrf::validate_external_url(
                origin,
                &octipus_models::ssrf::system_resolve,
            )
            .await
            .is_err()
        {
            return Err(SaveError::NotPublic);
        }
        let other: Option<String> = sqlx::query_scalar(
            "SELECT id::text FROM vault WHERE user_id = $1 AND is_active AND scope IN ('user', 'workspace')
               AND id <> $2::uuid AND metadata->'apiConnection'->>'id' = $3 LIMIT 1",
        )
        .bind(user)
        .bind(id)
        .bind(conn_id)
        .fetch_optional(&mut *tx)
        .await?;
        if other.is_some() {
            return Err(SaveError::Duplicate);
        }
    }
    let set = if config.is_some() {
        "jsonb_set(jsonb_set(coalesce(metadata, '{}'::jsonb), '{apiConnection}', $4::jsonb), '{apiConnectionNetwork}', $5::jsonb)"
    } else {
        "coalesce(metadata, '{}'::jsonb) - 'apiConnection' - 'apiConnectionNetwork'"
    };
    let mut update = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "UPDATE vault SET metadata = {set}, updated_at = {now} WHERE {OWNED} RETURNING id::text",
        now = super::vault::NOW_MS
    )))
    .bind(id)
    .bind(user)
    .bind(workspace);
    // The removal statement has no `$4`/`$5`: Postgres refuses extra binds.
    if let Some(c) = config {
        update = update
            .bind(c.to_string())
            .bind(Value::from(policy).to_string());
    }
    let changed = update.fetch_optional(&mut *tx).await?;
    if changed.is_none() {
        return Err(SaveError::NotFound);
    }
    let details = match config {
        None => serde_json::json!({ "removed": true }),
        Some(c) => {
            let mut d = serde_json::json!({
                "connection": c["id"],
                "origin": c["origin"],
                "methods": c["methods"],
                "authentication": c["auth"]["type"],
            });
            if auth_type == Some("login-token") {
                let mut posts = vec![c["auth"]["loginPath"].clone()];
                if let Some(r) = c["auth"].get("refreshPath") {
                    posts.push(r.clone());
                }
                d["authenticationPostEndpoints"] = Value::Array(posts);
            }
            d["tls"] = c
                .get("tls")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({ "mode": "system" }));
            d["networkPolicy"] = policy.into();
            d
        }
    };
    Ok(details)
}

// ── certificate inspection (inspectConnectionCertificate) ───────────────

/// Why an inspection failed: Node's 403 (`PublicCertificateDestinationError`)
/// or anything else (502).
pub(crate) enum InspectError {
    NotPublic,
    Failed(String),
}

/// Accepts any chain and keeps it: Node connects with
/// `rejectUnauthorized: false` and judges the chain afterwards.
#[derive(Debug)]
struct Keep {
    chain: std::sync::Mutex<Vec<rustls::pki_types::CertificateDer<'static>>>,
    provider: std::sync::Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Keep {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let mut chain = self
            .chain
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        chain.push(end_entity.clone().into_owned());
        chain.extend(intermediates.iter().map(|c| c.clone().into_owned()));
        Ok(rustls::client::danger::ServerCertVerified::assertion())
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

/// `inspectConnectionCertificate(origin, { publicOnly })`: the server's leaf
/// certificate, never an HTTP request or a credential.
pub(crate) async fn inspect_certificate(
    origin: &str,
    public_only: bool,
) -> Result<Value, InspectError> {
    use sha2::Digest as _;
    use std::sync::Arc;
    let failed = |e: &dyn std::fmt::Display| InspectError::Failed(e.to_string());
    // `serviceOrigin`.
    let url = url::Url::parse(origin).map_err(|e| failed(&e))?;
    if utf16(origin) > 2048
        || url.origin().ascii_serialization() != origin
        || url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(InspectError::Failed(
            "Use an HTTPS origin without a path".into(),
        ));
    }
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let literal: Option<std::net::IpAddr> = host.parse().ok();
    let address = if public_only {
        let vetted = octipus_models::ssrf::validate_external_url(
            url.as_str(),
            &octipus_models::ssrf::system_resolve,
        )
        .await
        .map_err(|_| InspectError::NotPublic)?;
        literal
            .or_else(|| vetted.first().copied())
            .ok_or(InspectError::NotPublic)?
            .to_string()
    } else {
        host.clone()
    };
    let port = url.port().unwrap_or(443);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let keep = Arc::new(Keep {
        chain: std::sync::Mutex::default(),
        provider: Arc::clone(&provider),
    });
    let config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| failed(&e))?
        .dangerous()
        .with_custom_certificate_verifier(
            Arc::clone(&keep) as Arc<dyn rustls::client::danger::ServerCertVerifier>
        )
        .with_no_client_auth();
    // An IP host sends no SNI, as Node's `servername: undefined`.
    let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| failed(&e))?;
    let handshake = async {
        let target = match address.parse::<std::net::IpAddr>() {
            Ok(ip) => std::net::SocketAddr::new(ip, port).to_string(),
            Err(_) => format!("{address}:{port}"),
        };
        let tcp = tokio::net::TcpStream::connect(target)
            .await
            .map_err(|e| failed(&e))?;
        tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name.clone(), tcp)
            .await
            .map_err(|e| failed(&e))
    };
    let stream = tokio::time::timeout(std::time::Duration::from_secs(10), handshake)
        .await
        .map_err(|_| InspectError::Failed("Certificate inspection timed out".into()))??;
    drop(stream);
    let chain = keep
        .chain
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let leaf = chain
        .first()
        .ok_or_else(|| InspectError::Failed("Server did not present a certificate".into()))?;
    let info =
        cert_info(leaf).ok_or_else(|| InspectError::Failed("unreadable certificate".into()))?;
    let verification = verification_error(&chain, &name, literal.is_some());
    let cut = |s: String| s.chars().take(200).collect::<String>();
    Ok(serde_json::json!({
        "origin": origin,
        "certificateSha256": hex(&sha2::Sha256::digest(leaf.as_ref())),
        "commonName": cut(info.subject_cn),
        "issuer": cut(info.issuer_cn),
        "validFrom": info.not_before,
        "validTo": info.not_after,
        "verificationError": verification.map(|e| cut(e.to_owned())),
    }))
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

/// `socket.authorized ? null : authorizationError` against Node's bundled
/// (Mozilla) roots, as OpenSSL's code names.
// ponytail: webpki's verdicts mapped onto the OpenSSL codes Node reports;
// rarer OpenSSL distinctions (path length, purpose) fold into the nearest one.
fn verification_error(
    chain: &[rustls::pki_types::CertificateDer<'static>],
    name: &rustls::pki_types::ServerName<'_>,
    ip_host: bool,
) -> Option<&'static str> {
    use rustls::CertificateError as C;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        std::sync::Arc::new(roots),
        std::sync::Arc::new(rustls::crypto::ring::default_provider()),
    )
    .build()
    .ok()?;
    let (leaf, rest) = chain.split_first()?;
    let now = rustls::pki_types::UnixTime::now();
    let err = rustls::client::danger::ServerCertVerifier::verify_server_cert(
        &*verifier,
        leaf,
        rest,
        name,
        &[],
        now,
    )
    .err()?;
    let self_signed = |c: &rustls::pki_types::CertificateDer<'_>| {
        cert_info(c).is_some_and(|i| i.issuer_raw == i.subject_raw)
    };
    Some(match err {
        rustls::Error::InvalidCertificate(C::Expired | C::ExpiredContext { .. }) => {
            "CERT_HAS_EXPIRED"
        }
        rustls::Error::InvalidCertificate(C::NotValidYet | C::NotValidYetContext { .. }) => {
            "CERT_NOT_YET_VALID"
        }
        rustls::Error::InvalidCertificate(
            C::NotValidForName | C::NotValidForNameContext { .. },
        ) => {
            let _ = ip_host;
            "ERR_TLS_CERT_ALTNAME_INVALID"
        }
        _ if rest.is_empty() && self_signed(leaf) => "DEPTH_ZERO_SELF_SIGNED_CERT",
        _ if rest.iter().any(self_signed) => "SELF_SIGNED_CERT_IN_CHAIN",
        _ if rest.is_empty() => "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
        _ => "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
    })
}

/// The parts of a certificate `getPeerCertificate()` reports here.
struct CertInfo {
    subject_cn: String,
    issuer_cn: String,
    subject_raw: Vec<u8>,
    issuer_raw: Vec<u8>,
    not_before: String,
    not_after: String,
}

/// One DER element: (tag, content, rest).
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, b) = b.split_first()?;
    let (&first, b) = b.split_first()?;
    let (len, b) = if first < 0x80 {
        (usize::from(first), b)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 || b.len() < n {
            return None;
        }
        (
            b[..n]
                .iter()
                .fold(0usize, |a, x| (a << 8) | usize::from(*x)),
            &b[n..],
        )
    };
    (b.len() >= len).then(|| (tag, &b[..len], &b[len..]))
}

/// The common names of an X.501 Name, as `String(cert.subject.CN)` joins them.
fn common_name(name: &[u8]) -> String {
    let mut out = vec![];
    let mut sets = name;
    while let Some((_, set, rest)) = der(sets) {
        sets = rest;
        let mut atvs = set;
        while let Some((_, atv, rest)) = der(atvs) {
            atvs = rest;
            if let Some((0x06, oid, value)) = der(atv)
                && oid == [0x55, 0x04, 0x03]
                && let Some((_, v, _)) = der(value)
            {
                out.push(String::from_utf8_lossy(v).into_owned());
            }
        }
    }
    out.join(",")
}

/// OpenSSL's `ASN1_TIME_print`: `Mar  4 00:00:00 2026 GMT`.
fn asn1_time(tag: u8, v: &[u8]) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let s = std::str::from_utf8(v).ok()?.trim_end_matches('Z');
    let (year, rest) = if tag == 0x17 {
        let yy: i32 = s.get(..2)?.parse().ok()?;
        (if yy < 50 { 2000 + yy } else { 1900 + yy }, s.get(2..)?)
    } else {
        (s.get(..4)?.parse().ok()?, s.get(4..)?)
    };
    let n = |r: std::ops::Range<usize>| rest.get(r).and_then(|x| x.parse::<u32>().ok());
    let month = MONTHS.get(usize::try_from(n(0..2)?).ok()?.checked_sub(1)?)?;
    Some(format!(
        "{month} {:>2} {:02}:{:02}:{:02} {year} GMT",
        n(2..4)?,
        n(4..6)?,
        n(6..8)?,
        n(8..10).unwrap_or(0)
    ))
}

fn cert_info(cert: &[u8]) -> Option<CertInfo> {
    let (_, certificate, _) = der(cert)?;
    let (_, tbs, _) = der(certificate)?;
    let mut rest = tbs;
    let (tag, _, r) = der(rest)?;
    if tag == 0xa0 {
        rest = r;
        rest = der(rest)?.2; // serial
    } else {
        rest = r; // that was the serial
    }
    rest = der(rest)?.2; // signature algorithm
    let (_, issuer, r) = der(rest)?;
    let (_, validity, r) = der(r)?;
    let (_, subject, _) = der(r)?;
    let (t1, nb, v) = der(validity)?;
    let (t2, na, _) = der(v)?;
    Some(CertInfo {
        subject_cn: common_name(subject),
        issuer_cn: common_name(issuer),
        subject_raw: subject.to_vec(),
        issuer_raw: issuer.to_vec(),
        not_before: asn1_time(t1, nb)?,
        not_after: asn1_time(t2, na)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok() -> Value {
        json!({"id": "crm", "origin": "https://api.example.com", "auth": {"type": "bearer"}, "methods": ["GET"]})
    }

    #[test]
    fn defaults_and_order() {
        assert_eq!(
            parse(&ok()).unwrap(),
            json!({"id": "crm", "origin": "https://api.example.com", "pathPrefix": "/",
                   "auth": {"type": "bearer"}, "methods": ["GET"], "allowInsecureHttp": false})
        );
        let mut v = ok();
        v["auth"] = json!({"type": "header", "name": "X-Api"});
        v["tls"] = json!({"mode": "pinned", "certificateSha256": "A".repeat(64)});
        let p = parse(&v).unwrap();
        assert_eq!(p["auth"]["prefix"], "");
        assert_eq!(p["tls"]["certificateSha256"], "a".repeat(64));
    }

    #[test]
    fn messages_follow_zod() {
        assert_eq!(
            parse(&json!({"origin": "nope"})).unwrap_err(),
            "Connection name: invalid or unsupported value; Server origin: invalid or unsupported value; Authentication: invalid or unsupported value; Allowed requests: invalid or unsupported value"
        );
        assert_eq!(
            parse(&json!("x")).unwrap_err(),
            "Connection settings: invalid or unsupported value"
        );
        // Format issues do not abort: the refinements run.
        let mut v = ok();
        v["origin"] = json!("http://api.example.com/x");
        assert_eq!(
            parse(&v).unwrap_err(),
            "Use an HTTPS origin without a path, or explicitly allow unencrypted HTTP"
        );
        v["id"] = json!("bad id");
        assert_eq!(
            parse(&v).unwrap_err(),
            "Connection name: invalid or unsupported value; Use an HTTPS origin without a path, or explicitly allow unencrypted HTTP"
        );
        // An unknown member aborts them.
        v["extra"] = json!(1);
        assert_eq!(
            parse(&v).unwrap_err(),
            "Connection name: invalid or unsupported value; Connection settings: invalid or unsupported value"
        );
        let mut v = ok();
        v["auth"] = json!({"type": "basic"});
        assert_eq!(parse(&v).unwrap_err(), "Invalid input");
        v["auth"] = json!({"type": "header-template", "name": "X", "template": "<a>"});
        assert_eq!(
            parse(&v).unwrap_err(),
            "Use exactly two named vault references, for example Prefix=<ENTRY_ID>=<ENTRY_SECRET>"
        );
        v["auth"] = json!({"type": "header-template", "name": "X", "template": "<a>=<b>"});
        v["headers"] = json!({"x": "1"});
        assert_eq!(
            parse(&v).unwrap_err(),
            "The authentication header cannot also be a public header"
        );
        v["headers"] = json!({"x-api-key": "1"});
        assert_eq!(
            parse(&v).unwrap_err(),
            "Put authentication in the Authentication fields; request routing headers are not allowed here"
        );
    }

    #[test]
    fn templates() {
        assert_eq!(
            template_references("A=<a>=<b>"),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(template_references("<a><a>"), None);
        assert_eq!(template_references("<a>=<b>>"), None);
    }
}
