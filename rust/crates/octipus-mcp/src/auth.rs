//! Authentication for requests from the MCP server to the Octipus backend
//! (port of `mcp-server/src/auth.ts`).
//!
//! An API key wins; otherwise a username and password log in through
//! `/api/auth/login-mobile` and the session token is cached until shortly
//! before the server-given expiry. Concurrent callers share one login.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::Mutex;

const LOGIN_DEVICE_NAME: &str = "Octipus MCP server";

#[derive(Clone, Default)]
pub struct AuthConfig {
    pub api_key: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// An environment variable, unset when empty (as `process.env.X || …` read it).
pub fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

impl AuthConfig {
    pub fn from_env() -> Self {
        Self {
            api_key: env("OCTIPUS_API_KEY"),
            username: env("OCTIPUS_USER"),
            password: env("OCTIPUS_PASSWORD"),
        }
    }
}

#[derive(Default)]
struct Cached {
    token: Option<String>,
    refresh_at_ms: f64,
}

pub struct AuthSession {
    config: AuthConfig,
    http: reqwest::Client,
    // Held across a login: that is what makes concurrent callers share it.
    cached: Mutex<Cached>,
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

impl AuthSession {
    pub fn new(config: AuthConfig, http: reqwest::Client) -> Self {
        Self {
            config,
            http,
            cached: Mutex::new(Cached::default()),
        }
    }

    pub fn can_refresh(&self) -> bool {
        self.config.api_key.is_none()
            && self.config.username.is_some()
            && self.config.password.is_some()
    }

    /// The `Authorization` header value, if any.
    pub async fn header(&self, base_url: &str) -> Result<Option<String>, String> {
        self.header_at(base_url, None).await
    }

    async fn header_at(&self, base_url: &str, now: Option<f64>) -> Result<Option<String>, String> {
        if let Some(key) = &self.config.api_key {
            return Ok(Some(bearer(key)));
        }
        let (username, password) = match (&self.config.username, &self.config.password) {
            (None, None) => return Ok(None),
            (Some(u), Some(p)) => (u, p),
            _ => {
                return Err(
                    "Both OCTIPUS_USER and OCTIPUS_PASSWORD are required for credential login"
                        .into(),
                );
            }
        };
        let mut cached = self.cached.lock().await;
        if let Some(token) = &cached.token
            && now.unwrap_or_else(now_ms) < cached.refresh_at_ms
        {
            return Ok(Some(bearer(token)));
        }
        let (token, refresh_at_ms) = self.login(base_url, username, password).await?;
        *cached = Cached {
            token: Some(token.clone()),
            refresh_at_ms,
        };
        Ok(Some(bearer(&token)))
    }

    /// Log in again only if the rejected token is still the current one; a
    /// concurrent caller may already have replaced it.
    pub async fn refresh_after_unauthorized(
        &self,
        base_url: &str,
        rejected: Option<&str>,
    ) -> Result<Option<String>, String> {
        if !self.can_refresh() {
            return Ok(None);
        }
        {
            let mut cached = self.cached.lock().await;
            let rejected = rejected.and_then(|h| h.strip_prefix("Bearer "));
            if rejected.is_none() || rejected == cached.token.as_deref() {
                *cached = Cached::default();
            }
        }
        self.header(base_url).await
    }

    async fn login(
        &self,
        base_url: &str,
        username: &str,
        password: &str,
    ) -> Result<(String, f64), String> {
        let res = self
            .http
            .post(format!("{base_url}/api/auth/login-mobile"))
            .header("Content-Type", "application/json")
            .body(json!({ "username": username, "password": password, "deviceName": LOGIN_DEVICE_NAME }).to_string())
            .send()
            .await
            .map_err(|_| "fetch failed".to_owned())?;
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        let payload: Option<Value> = serde_json::from_str(&text).ok();
        if !status.is_success() {
            // Never echo the body: it may repeat the submitted credentials.
            let totp =
                payload.as_ref().and_then(|p| p.get("requiresTOTP")) == Some(&Value::Bool(true));
            return Err(format!(
                "Login failed: {}{}",
                status.as_u16(),
                if totp { " (TOTP is required)" } else { "" }
            ));
        }
        // Node's `res.json()` throws V8's SyntaxError text; reproduce it.
        let Some(data) = payload else {
            return Err(crate::v8_json::parse_error(&text)
                .unwrap_or_else(|| "Login response is not valid JSON".into()));
        };
        if !(data.is_object() || data.is_array()) {
            return Err("Login response is not an object".into());
        }
        let token = data
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or("Login response missing token")?;
        let expires = data
            .get("expiresAt")
            .and_then(Value::as_str)
            .ok_or("Login response missing expiresAt")?;
        let now = now_ms();
        let expires_at = parse_iso_ms(expires)
            .filter(|e| *e > now)
            .ok_or("Login response has invalid or expired expiresAt")?;
        let lifetime = expires_at - now;
        Ok((
            token.to_owned(),
            expires_at - (30_000f64).min((lifetime / 2.0).floor()),
        ))
    }
}

/// Milliseconds since the epoch for an ISO 8601 date-time with `Z` or a
/// `±HH:MM` offset (what `Date#toISOString` and the backend send).
// ponytail: ISO 8601 date-times only, not every format `new Date()` accepts; add a date crate if another format shows up.
#[allow(clippy::many_single_char_names)] // the date-algorithm names
fn parse_iso_ms(s: &str) -> Option<f64> {
    let num = |r: std::ops::Range<usize>| {
        let digits = s.get(r)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| digits.parse::<i64>().ok())?
    };
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (y, mo, d, h, mi, sec) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    let mut rest = &s[19..];
    let mut frac = 0.0;
    if let Some(after) = rest.strip_prefix('.') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        frac = format!("0.{}", after.get(..digits)?).parse::<f64>().ok()?;
        rest = &after[digits..];
    }
    let offset_min = match rest {
        "Z" | "z" => 0,
        _ if rest.len() == 6
            && matches!(rest.as_bytes()[0], b'+' | b'-')
            && rest.as_bytes()[3] == b':' =>
        {
            let hours = rest.get(1..3)?;
            let minutes = rest.get(4..6)?;
            if !hours
                .bytes()
                .chain(minutes.bytes())
                .all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let (hours, minutes) = (hours.parse::<i64>().ok()?, minutes.parse::<i64>().ok()?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            let m = hours * 60 + minutes;
            if rest.starts_with('-') { -m } else { m }
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60;
    #[allow(clippy::cast_precision_loss)] // epoch seconds stay far below 2^52
    Some((secs as f64 + frac) * 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn server_expiry_refreshes_at_the_boundary_without_sleeping() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let logins = Arc::new(AtomicUsize::new(0));
        let seen = logins.clone();
        let app = axum::Router::new().route(
            "/api/auth/login-mobile",
            axum::routing::post(move || {
                let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    axum::Json(json!({
                        "token": format!("fixture-session-{n}"),
                        "expiresAt": "2099-01-01T00:00:00Z"
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        let auth = AuthSession::new(
            AuthConfig {
                username: Some("alice".into()),
                password: Some("secret".into()),
                ..AuthConfig::default()
            },
            reqwest::Client::new(),
        );
        assert_eq!(
            auth.header(&url).await,
            Ok(Some("Bearer fixture-session-1".into()))
        );
        let refresh_at = auth.cached.lock().await.refresh_at_ms;
        let expected = parse_iso_ms("2099-01-01T00:00:00Z").expect("expiry") - 30_000.0;
        assert!((refresh_at - expected).abs() < f64::EPSILON);
        assert_eq!(
            auth.header_at(&url, Some(refresh_at - 1.0)).await,
            Ok(Some("Bearer fixture-session-1".into()))
        );
        assert_eq!(logins.load(Ordering::SeqCst), 1);
        assert_eq!(
            auth.header_at(&url, Some(refresh_at)).await,
            Ok(Some("Bearer fixture-session-2".into()))
        );
        assert_eq!(logins.load(Ordering::SeqCst), 2);
        server.abort();
        assert!(server.await.expect_err("cancelled").is_cancelled());
    }

    #[test]
    fn iso_dates_parse_like_date_parse() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00.000Z"), Some(0.0));
        assert_eq!(
            parse_iso_ms("2026-11-25T03:29:00.500Z"),
            Some(1_795_577_340_500.0)
        );
        assert_eq!(
            parse_iso_ms("2026-11-25T04:29:00.500+01:00"),
            Some(1_795_577_340_500.0)
        );
        assert_eq!(
            parse_iso_ms("2000-02-29T00:00:00Z"),
            Some(951_782_400_000.0)
        );
        assert_eq!(parse_iso_ms("not a date"), None);
        assert_eq!(parse_iso_ms("2026-13-01T00:00:00Z"), None);
    }

    #[test]
    fn malformed_expiry_is_rejected_without_panicking() {
        for expiry in [
            "2099-01-01T00:00:00é0000",
            "2099-01-01T00:00:00+24:00",
            "2099-01-01T00:00:00+00:60",
            "2099-01-01T-1:00:00Z",
            "2099-01-01T00:-1:00Z",
            "2099-01-01T00:00:-1Z",
        ] {
            assert_eq!(parse_iso_ms(expiry), None, "{expiry}");
        }
    }

    #[tokio::test]
    async fn api_key_wins_without_login() {
        let config = AuthConfig {
            api_key: Some("octi_api".into()),
            username: Some("alice".into()),
            password: Some("secret".into()),
        };
        let auth = AuthSession::new(config, reqwest::Client::new());
        assert_eq!(
            auth.header("http://127.0.0.1:9").await,
            Ok(Some("Bearer octi_api".into()))
        );
        assert!(!auth.can_refresh());
    }

    #[tokio::test]
    async fn partial_credentials_fail_before_a_request() {
        let config = AuthConfig {
            username: Some("alice".into()),
            ..AuthConfig::default()
        };
        let auth = AuthSession::new(config, reqwest::Client::new());
        let err = auth
            .header("http://127.0.0.1:9")
            .await
            .expect_err("partial config");
        assert!(err.contains("Both OCTIPUS_USER and OCTIPUS_PASSWORD are required"));
    }
}
