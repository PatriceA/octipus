//! The request guards of the Node application, as pure functions:
//! non-canonical paths (src/api/http/t.ts), public paths and routes and the
//! auth guard (src/api/middleware/auth-guard.ts), the admin guard
//! (src/api/admin-guard.ts), the module guard (src/api/module-guard.ts,
//! src/modules/*), the rate-limit path rules (src/api/middleware/rate-limit.ts),
//! CORS (src/api/http/cors.ts) and the security headers (src/api/server.ts).

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde_json::{Value, json};

use super::auth::Principal;

/// A short-circuit answer: status and JSON body.
pub type Refusal = (StatusCode, Value);

/// `isNonCanonicalPath`: an unreserved character percent-encoded, or a `%`
/// that is not a valid escape.
#[must_use]
pub fn is_non_canonical_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.iter()
        .enumerate()
        .filter(|(_, c)| **c == b'%')
        .any(|(i, _)| {
            let hex = path
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()));
            hex.and_then(|h| u8::from_str_radix(h, 16).ok())
                .is_none_or(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'~'))
        })
}

const PUBLIC_PATH_PREFIXES: &[&str] = &[
    "/api/auth/login",
    "/api/auth/login-mobile",
    "/api/auth/register",
    "/api/auth/passkey/",
    "/api/health/live",
    "/api/health/ready",
    "/api/settings/setup-status",
];

const PUBLIC_HEALTH_PATHS: &[&str] = &[
    "/api/health",
    "/api/health/",
    "/api/health/database",
    "/api/health/storage",
];

/// `isPublicPath`.
#[must_use]
pub fn is_public_path(path: &str) -> bool {
    if let Some(rest) = path.strip_prefix("/api/auth/oauth/") {
        // `/^\/api\/auth\/oauth\/\w+\/callback/`
        let word = rest
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count();
        if word > 0 && rest[word..].starts_with("/callback") {
            return true;
        }
        // What sign-in services read about Octipus; it holds only its address.
        if rest.starts_with("mcp_") && &rest[word..] == "/client.json" {
            return true;
        }
    }
    if PUBLIC_HEALTH_PATHS.contains(&path) {
        return true;
    }
    let token32 = |s: &str| {
        s.len() == 32
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    };
    [
        "/api/plugin-host/",
        "/api/webhooks/",
        "/api/hooks/incoming/",
        "/api/voice/webhook/",
        "/api/channels/whatsapp/webhook",
        "/api/scim/",
        "/api/saml/",
        "/api/metrics/",
    ]
    .iter()
    .any(|p| path.starts_with(p))
        || path.strip_prefix("/api/media/public/").is_some_and(token32)
        || path == "/api/devices/pair/redeem"
        || path == "/api/metrics"
        || PUBLIC_PATH_PREFIXES.iter().any(|p| path.starts_with(p))
}

/// `isPublicRoute`: method and exact shape.
#[must_use]
pub fn is_public_route(method: &Method, path: &str) -> bool {
    let one_segment = |prefix: &str| {
        path.strip_prefix(prefix)
            .is_some_and(|r| !r.is_empty() && !r.contains('/'))
    };
    // A calendar app holds only the secret link (`routes::calendar_feed`).
    if matches!(*method, Method::GET | Method::HEAD) && one_segment("/api/feeds/calendar/") {
        return true;
    }
    match *method {
        Method::GET => {
            one_segment("/api/invites/")
                || path == "/api/auth/registration"
                || one_segment("/api/forms/")
                || path
                    .strip_prefix("/api/plugin-ui/")
                    .and_then(|r| r.split_once('/'))
                    .is_some_and(|(id, file)| !id.is_empty() && !file.is_empty())
        }
        Method::POST => one_segment("/api/forms/"),
        _ => false,
    }
}

/// The auth guard: 401 for an anonymous request to a guarded, non-public path.
#[must_use]
pub fn auth_guard(method: &Method, path: &str, principal: &Principal) -> Option<Refusal> {
    let guarded = path.starts_with("/api/") || path.starts_with("/v1/");
    if method == Method::OPTIONS
        || !guarded
        || is_public_path(path)
        || is_public_route(method, path)
    {
        return None;
    }
    (!principal.is_authenticated()).then(|| {
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        )
    })
}

/// `adminDenied`: 401 without a signed-in user, 403 for a non-admin.
#[must_use]
pub fn admin_denied(principal: &Principal) -> Option<Refusal> {
    if !principal.is_authenticated() {
        return Some((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    }
    (!principal.is_admin()).then(|| {
        (
            StatusCode::FORBIDDEN,
            json!({ "error": "Admin access required" }),
        )
    })
}

/// `(module id, route prefixes)` of `MODULES` (src/modules/index.ts order).
/// No module depends on another, so "effective" equals "listed and known".
const MODULES: &[(&str, &[&str])] = &[
    (
        "business",
        &[
            "/api/cases",
            "/api/contacts",
            "/api/record-types",
            "/api/records",
            "/api/forms",
        ],
    ),
    ("mail", &["/api/mail"]),
    ("scan-folders", &["/api/scan-folders"]),
    ("protection", &["/api/protection"]),
    ("recall", &["/api/context-hooks"]),
    ("inbox", &["/api/email", "/api/calendar"]),
    (
        "artifacts",
        &[
            "/api/artifacts",
            "/a",
            "/__artifacts__",
            "/octipus-artifact-client.js",
        ],
    ),
    ("people", &[]),
    ("voice", &["/api/voice", "/voice"]),
    (
        "channels",
        &[
            "/api/auth/channel-bindings",
            "/api/auth/link",
            "/api/me/group-channels",
            "/api/channels",
            "/api/admin/group-channels",
            "/api/admin/notification-destinations",
        ],
    ),
];

/// `moduleOffResponse`. ponytail: only the raw path is checked; `routedPath`
/// decodes escapes the non-canonical check already refused for unreserved
/// characters, so it cannot change which ASCII module prefix matches.
#[must_use]
pub fn module_off(path: &str, enabled: &[String]) -> Option<Refusal> {
    let (id, _) = MODULES.iter().find(|(_, routes)| {
        routes
            .iter()
            .any(|p| path == *p || path.strip_prefix(p).is_some_and(|r| r.starts_with('/')))
    })?;
    (!enabled.iter().any(|e| e == id)).then(|| {
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Not found", "code": "module_off", "module": id }),
        )
    })
}

/// `isCredentialAttempt`.
#[must_use]
pub fn is_credential_attempt(path: &str) -> bool {
    [
        "/api/auth/login",
        "/api/auth/register",
        "/api/auth/passkey",
        "/api/auth/oauth",
        "/api/auth/password",
        "/api/auth/totp",
        "/api/auth/2fa",
        "/api/auth/channel-bindings/redeem",
        "/api/invites/",
    ]
    .iter()
    .any(|p| path.starts_with(p))
}

/// `apiRateWorkload`.
#[must_use]
pub fn rate_workload(path: &str, method: &Method) -> &'static str {
    let indexing = method == Method::POST
        && ["/api/code-index/cocoindex/", "/api/connectors/cocoindex/"]
            .iter()
            .any(|p| {
                path.strip_prefix(p)
                    .is_some_and(|r| r == "document/embeddings" || r == "query/embeddings")
            });
    if indexing { "indexing" } else { "api" }
}

/// `DESKTOP_ORIGINS` (src/api/desktop-origins.ts).
const DESKTOP_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:3008",
];

/// The CORS headers of a non-preflight response (`allowOrigin`).
#[must_use]
pub fn cors_headers(origins: &[String], origin: Option<&str>) -> Vec<(HeaderName, String)> {
    let wildcard = origins.iter().any(|o| o == "*");
    let allowed = if wildcard {
        Some(origin.unwrap_or("*").to_owned())
    } else {
        origin
            .filter(|o| origins.iter().any(|x| x == o) || DESKTOP_ORIGINS.contains(o))
            .map(str::to_owned)
    };
    let Some(allowed) = allowed else {
        return vec![];
    };
    let mut out = vec![
        (
            HeaderName::from_static("access-control-allow-origin"),
            allowed,
        ),
        (HeaderName::from_static("vary"), "Origin".to_owned()),
    ];
    if !wildcard {
        out.push((
            HeaderName::from_static("access-control-allow-credentials"),
            "true".to_owned(),
        ));
    }
    out
}

/// The security-header after-hook of `createServer`: set, or default (`??=`).
pub fn security_headers(path: &str, headers: &mut HeaderMap) {
    let set = |h: &mut HeaderMap, name: &'static str, value: &'static str| {
        h.insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    };
    let default = |h: &mut HeaderMap, name: &'static str, value: &'static str| {
        h.entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    };
    set(headers, "x-content-type-options", "nosniff");
    set(headers, "x-xss-protection", "0");
    default(
        headers,
        "referrer-policy",
        "strict-origin-when-cross-origin",
    );
    set(
        headers,
        "strict-transport-security",
        "max-age=31536000; includeSubDomains",
    );
    let framed = path.starts_with("/a/")
        || path.starts_with("/__artifacts__/")
        || path.starts_with("/api/plugin-ui/");
    if !framed {
        default(headers, "x-frame-options", "DENY");
        default(
            headers,
            "content-security-policy",
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' ws: wss:",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::auth::{Credential, User};

    fn user(admin: bool) -> Principal {
        Principal {
            user: Some(User {
                id: "u".into(),
                username: "u".into(),
                is_admin: admin,
                scopes: vec![],
                credential: Credential::ApiToken,
                actor_user_id: None,
            }),
            workspace: None,
        }
    }

    #[test]
    fn non_canonical_paths() {
        for p in [
            "/api/c%61ses",
            "/api/%7E",
            "/api/x%",
            "/api/x%2",
            "/api/x%zz",
            "/api/%2d",
        ] {
            assert!(is_non_canonical_path(p), "{p}");
        }
        for p in [
            "/api/notifications",
            "/api/a%20b",
            "/api/a%2Fb",
            "/api/%C3%A4",
        ] {
            assert!(!is_non_canonical_path(p), "{p}");
        }
    }

    #[test]
    fn auth_guard_refuses_anonymous_on_guarded_paths_only() {
        let anon = Principal::ANONYMOUS;
        let refused = auth_guard(&Method::GET, "/api/notifications", &anon).unwrap();
        assert_eq!(
            refused,
            (
                StatusCode::UNAUTHORIZED,
                json!({"error": "Authentication required"})
            )
        );
        assert!(auth_guard(&Method::POST, "/v1/chat/completions", &anon).is_some());
        assert!(auth_guard(&Method::GET, "/api/notifications", &user(false)).is_none());
        assert!(auth_guard(&Method::OPTIONS, "/api/notifications", &anon).is_none());
        assert!(auth_guard(&Method::GET, "/health", &anon).is_none());
        // `/api` itself (no trailing slash) is not a guarded surface.
        assert!(auth_guard(&Method::GET, "/api", &anon).is_none());
    }

    #[test]
    fn public_paths_and_routes() {
        for p in [
            "/api/auth/oauth/google/callback",
            "/api/auth/oauth/x_1/callback?x",
            "/api/health",
            "/api/health/storage",
            "/api/health/live/x",
            "/api/metrics",
            "/api/metrics/x",
            "/api/media/public/abcdefghijklmnopqrstuvwxyz012345",
            "/api/settings/setup-status",
            "/api/auth/login-mobile",
        ] {
            assert!(is_public_path(p), "{p}");
        }
        for p in [
            "/api/auth/oauth/google/accounts",
            "/api/auth/oauth//callback",
            "/api/health/detailed",
            "/api/metrics-admin",
            "/api/media/public/short",
            "/api/notifications",
        ] {
            assert!(!is_public_path(p), "{p}");
        }
        assert!(is_public_route(&Method::GET, "/api/invites/tok"));
        assert!(!is_public_route(&Method::POST, "/api/invites/tok"));
        assert!(!is_public_route(&Method::GET, "/api/invites/tok/accept"));
        assert!(is_public_route(&Method::POST, "/api/forms/f"));
        assert!(is_public_route(&Method::GET, "/api/plugin-ui/p/index.html"));
        assert!(!is_public_route(&Method::GET, "/api/plugin-ui/p"));
        assert!(!is_public_route(&Method::DELETE, "/api/forms/f"));
        let feed = "/api/feeds/calendar/token.ics";
        assert!(is_public_route(&Method::GET, feed));
        assert!(is_public_route(&Method::HEAD, feed));
        assert!(!is_public_route(&Method::POST, feed));
        assert!(!is_public_route(&Method::GET, "/api/feeds/calendar/"));
        assert!(!is_public_route(&Method::GET, "/api/me/calendar-feed"));
    }

    #[test]
    fn admin_guard_distinguishes_anonymous_and_non_admin() {
        assert_eq!(
            admin_denied(&Principal::ANONYMOUS).unwrap().0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            admin_denied(&user(false)),
            Some((
                StatusCode::FORBIDDEN,
                json!({"error": "Admin access required"})
            ))
        );
        assert_eq!(admin_denied(&user(true)), None);
    }

    #[test]
    fn module_guard_hides_routes_of_disabled_modules() {
        let off = module_off("/api/cases/1", &[]).unwrap();
        assert_eq!(
            off,
            (
                StatusCode::NOT_FOUND,
                json!({"error": "Not found", "code": "module_off", "module": "business"})
            )
        );
        assert!(module_off("/api/cases", &["business".into()]).is_none());
        assert!(module_off("/api/casesx", &[]).is_none());
        assert!(module_off("/api/notifications", &[]).is_none());
        assert_eq!(module_off("/a", &[]).unwrap().1["module"], "artifacts");
    }

    #[test]
    fn rate_limit_path_rules() {
        assert!(is_credential_attempt("/api/auth/login"));
        assert!(is_credential_attempt("/api/invites/x/accept"));
        assert!(!is_credential_attempt("/api/notifications"));
        assert_eq!(
            rate_workload("/api/code-index/cocoindex/query/embeddings", &Method::POST),
            "indexing"
        );
        assert_eq!(
            rate_workload("/api/code-index/cocoindex/query/embeddings", &Method::GET),
            "api"
        );
        assert_eq!(rate_workload("/api/notifications", &Method::POST), "api");
    }

    #[test]
    fn cors_allows_listed_and_desktop_origins_only() {
        let list = vec!["http://localhost:3001".to_owned()];
        assert!(cors_headers(&list, Some("http://evil.example")).is_empty());
        assert!(cors_headers(&list, None).is_empty());
        let h = cors_headers(&list, Some("tauri://localhost"));
        assert_eq!(h.len(), 3);
        assert_eq!(h[0].1, "tauri://localhost");
        let star = vec!["*".to_owned()];
        let h = cors_headers(&star, None);
        assert_eq!((h.len(), h[0].1.as_str()), (2, "*"));
    }

    #[test]
    fn security_headers_keep_a_handler_policy() {
        let mut h = HeaderMap::new();
        h.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'none'"),
        );
        security_headers("/api/notifications", &mut h);
        assert_eq!(h["content-security-policy"], "default-src 'none'");
        assert_eq!(h["x-frame-options"], "DENY");
        let mut framed = HeaderMap::new();
        security_headers("/api/plugin-ui/p/x", &mut framed);
        assert!(framed.get("x-frame-options").is_none());
        assert_eq!(framed["x-content-type-options"], "nosniff");
    }
}
