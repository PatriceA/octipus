//! HTTP client for the Octipus backend REST API (port of
//! `mcp-server/src/client.ts`): auth headers, one credential refresh on 401,
//! a per-request timeout, and `ApiError` for non-2xx answers.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::auth::{AuthConfig, AuthSession};

/// The client gives up on a request after this long; the server may still be working on it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug)]
pub enum ClientError {
    /// A non-2xx answer, with its status and (JSON when it parses) body.
    Api {
        message: String,
        status: u16,
        body: Value,
    },
    /// Cut off by the client timeout; the server may still be running it.
    Timeout,
    Other(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api { message, .. } | Self::Other(message) => f.write_str(message),
            // The message Node's AbortSignal.timeout gave, which models already read.
            Self::Timeout => f.write_str("The operation was aborted due to timeout"),
        }
    }
}

fn transport_error(err: &reqwest::Error) -> ClientError {
    if err.is_timeout() {
        ClientError::Timeout
    } else {
        ClientError::Other("fetch failed".into())
    }
}

/// The modules that are on and the capabilities that are configured
/// (docs/MODULES.md → Capability gates). `capabilities: None` is a server
/// from before capabilities: every capability then counts as configured.
#[derive(Clone, Debug, PartialEq)]
pub struct ModulesState {
    pub enabled: Vec<String>,
    pub capabilities: Option<HashMap<String, bool>>,
}

/// The `Idempotency-Key` for a call that creates work (docs/API.md);
/// `suffix` keys a helper request the call makes first.
pub fn idempotency_key(key: Option<&str>, suffix: Option<&str>) -> Option<String> {
    key.map(|k| suffix.map_or_else(|| k.to_owned(), |s| format!("{k}:{s}")))
}

/// `body` without the absent values, as `JSON.stringify` drops `undefined`.
pub fn pick(args: &Map<String, Value>, keys: &[(&str, &str)]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|(from, to)| Some(((*to).to_owned(), args.get(*from)?.clone())))
        .collect()
}

pub struct OctiClient {
    base_url: String,
    http: reqwest::Client,
    auth: AuthSession,
}

impl OctiClient {
    pub fn new(base_url: &str, auth: AuthConfig) -> Self {
        let http = reqwest::Client::new();
        Self {
            base_url: base_url.to_owned(),
            auth: AuthSession::new(auth, http.clone()),
            http,
        }
    }

    /// A successful response as it came (binary bodies: speech).
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        idempotency: Option<String>,
    ) -> Result<reqwest::Response, ClientError> {
        let url = format!("{}{path}", self.base_url);
        let attempt = |authorization: Option<String>| {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .timeout(REQUEST_TIMEOUT)
                .header("Content-Type", "application/json");
            if let Some(value) = authorization {
                req = req.header("Authorization", value);
            }
            if let Some(key) = &idempotency {
                req = req.header("Idempotency-Key", key);
            }
            if let Some(body) = body {
                req = req.body(body.to_string());
            }
            req.send()
        };
        let authorization = self
            .auth
            .header(&self.base_url)
            .await
            .map_err(ClientError::Other)?;
        let mut res = attempt(authorization.clone())
            .await
            .map_err(|e| transport_error(&e))?;
        if res.status() == 401 && self.auth.can_refresh() {
            let refreshed = self
                .auth
                .refresh_after_unauthorized(&self.base_url, authorization.as_deref())
                .await
                .map_err(ClientError::Other)?;
            if refreshed.is_some() {
                res = attempt(refreshed).await.map_err(|e| transport_error(&e))?;
            }
        }
        if !res.status().is_success() {
            let status = res.status().as_u16();
            let text = res.text().await.unwrap_or_default();
            let body = serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.clone()));
            return Err(ClientError::Api {
                message: format!("API {method} {path} failed: {status} {text}"),
                status,
                body,
            });
        }
        Ok(res)
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        idempotency: Option<String>,
    ) -> Result<Value, ClientError> {
        let res = self.send(method, path, body, idempotency).await?;
        let text = res.text().await.map_err(|e| transport_error(&e))?;
        // `res.json()` throws V8's JSON.parse SyntaxError.
        serde_json::from_str(&text).map_err(|e| {
            ClientError::Other(
                crate::v8_json::parse_error(&text)
                    .unwrap_or_else(|| format!("Unexpected response, not valid JSON: {e}")),
            )
        })
    }

    pub async fn get(&self, path: &str) -> Result<Value, ClientError> {
        self.request(Method::GET, path, None, None).await
    }

    pub async fn post(
        &self,
        path: &str,
        body: &Value,
        idempotency: Option<String>,
    ) -> Result<Value, ClientError> {
        self.request(Method::POST, path, Some(body), idempotency)
            .await
    }

    pub async fn modules_state(&self) -> Result<ModulesState, ClientError> {
        let res = self.get("/api/modules").await?;
        let enabled = res
            .get("enabled")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let capabilities = res
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|c| {
                        Some((
                            c.get("id")?.as_str()?.to_owned(),
                            c.get("on") == Some(&Value::Bool(true)),
                        ))
                    })
                    .collect()
            });
        Ok(ModulesState {
            enabled,
            capabilities,
        })
    }

    /// A session for chat or a spawned agent to run in.
    pub async fn create_session(
        &self,
        channel_type: &str,
        title: &str,
        context: Option<Value>,
        key: Option<&str>,
    ) -> Result<Value, ClientError> {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let mut body = json!({ "channelType": channel_type, "channelId": format!("mcp-{}", base36(millis)), "title": title });
        if let (Some(context), Some(map)) = (context, body.as_object_mut()) {
            map.insert("context".into(), context);
        }
        self.post(
            "/api/sessions",
            &body,
            idempotency_key(key, Some("session")),
        )
        .await
    }

    /// Run one backend tool and return what it returned (`{ result }` unwrapped).
    pub async fn execute_tool(
        &self,
        tool: &str,
        name: &str,
        args: Map<String, Value>,
        key: Option<&str>,
    ) -> Result<Option<Value>, ClientError> {
        let res = self
            .post(
                &format!("/api/tools/{tool}/tools/{name}/execute"),
                &json!({ "args": args }),
                idempotency_key(key, None),
            )
            .await?;
        if let Some(error) = res.get("error").filter(|e| truthy(e)) {
            return Err(ClientError::Other(js_string(Some(error))));
        }
        // `None`: no `result`, JavaScript's `undefined`.
        Ok(res.get("result").cloned())
    }
}

fn base36(mut n: u128) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(DIGITS[usize::try_from(n % 36).unwrap_or(0)]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// JavaScript truthiness of a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `${value}` in a JavaScript template literal.
pub fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                if v.is_null() {
                    String::new()
                } else {
                    js_string(Some(v))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        // `String(1.0)` is "1": integral floats print without a fraction.
        Some(Value::Number(n)) if n.is_f64() => {
            let f = n.as_f64().unwrap_or_default();
            if f.fract() == 0.0 && f.abs() < 1e21 {
                format!("{f:.0}")
            } else {
                n.to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    use super::*;

    type Calls = Arc<Mutex<Vec<(String, Option<String>, Option<String>)>>>;

    /// A backend whose answer per request is decided by `answer(path, authorization, call number)`.
    async fn backend(
        answer: impl Fn(&str, Option<&str>, usize) -> (u16, String) + Clone + Send + Sync + 'static,
    ) -> (String, Calls) {
        let calls: Calls = Arc::default();
        let seen = calls.clone();
        let app = Router::new().fallback(move |req: Request| {
            let (seen, answer) = (seen.clone(), answer.clone());
            async move {
                let header = |name: &str| {
                    req.headers()
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned)
                };
                let path = req.uri().path().to_owned();
                let (auth, key) = (header("authorization"), header("idempotency-key"));
                let n = {
                    let mut calls = seen.lock().expect("calls");
                    calls.push((path.clone(), auth.clone(), key));
                    calls.iter().filter(|c| c.0 == path).count()
                };
                let (status, body) = answer(&path, auth.as_deref(), n);
                (StatusCode::from_u16(status).expect("status"), body).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        (url, calls)
    }

    fn login(token: &str) -> (u16, String) {
        let expires = SystemTime::now() + Duration::from_mins(2);
        let secs = expires.duration_since(UNIX_EPOCH).expect("epoch").as_secs();
        let days = secs / 86_400;
        // Build an ISO string through the same arithmetic the parser inverts.
        let (y, m, d) = civil(i64::try_from(days).expect("days"));
        let rem = secs % 86_400;
        (200, json!({ "token": token, "expiresAt": format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z", rem / 3600, rem % 3600 / 60, rem % 60) }).to_string())
    }

    fn civil(z: i64) -> (i64, i64, i64) {
        let z = z + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        (yoe + era * 400 + i64::from(m <= 2), m, d)
    }

    fn credentials() -> AuthConfig {
        AuthConfig {
            username: Some("alice".into()),
            password: Some("secret".into()),
            ..AuthConfig::default()
        }
    }

    #[tokio::test]
    async fn retries_one_401_after_refreshing_a_credential_session() {
        let (url, calls) = backend(|path, _, n| {
            if path.ends_with("/login-mobile") {
                login(&format!("session-{n}"))
            } else if n == 1 {
                (401, "expired".into())
            } else {
                (200, r#"{"models":[]}"#.into())
            }
        })
        .await;
        let client = OctiClient::new(&url, credentials());
        assert_eq!(
            client.get("/api/models").await.expect("models"),
            json!({ "models": [] })
        );
        let auths: Vec<_> = calls
            .lock()
            .expect("calls")
            .iter()
            .map(|c| c.1.clone())
            .collect();
        assert_eq!(
            auths,
            [
                None,
                Some("Bearer session-1".into()),
                None,
                Some("Bearer session-2".into())
            ]
        );
    }

    #[tokio::test]
    async fn stops_after_one_credential_retry() {
        let (url, calls) = backend(|path, _, n| {
            if path.ends_with("/login-mobile") {
                login(&format!("session-{n}"))
            } else {
                (401, "still unauthorized".into())
            }
        })
        .await;
        let err = OctiClient::new(&url, credentials())
            .get("/api/models")
            .await
            .expect_err("401");
        assert!(
            err.to_string().contains("failed: 401 still unauthorized"),
            "{err}"
        );
        let calls = calls.lock().expect("calls");
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.0.ends_with("/login-mobile"))
                .count(),
            2
        );
        assert_eq!(calls.iter().filter(|c| c.0 == "/api/models").count(), 2);
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_login_and_one_refresh() {
        let (url, calls) = backend(|path, auth, n| {
            if path.ends_with("/login-mobile") {
                login(&format!("session-{n}"))
            } else if auth == Some("Bearer session-1") {
                (401, "expired".into())
            } else {
                (200, r#"{"models":[]}"#.into())
            }
        })
        .await;
        let client = OctiClient::new(&url, credentials());
        let (a, b) = tokio::join!(client.get("/api/models"), client.get("/api/models"));
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(
            calls
                .lock()
                .expect("calls")
                .iter()
                .filter(|c| c.0.ends_with("/login-mobile"))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn a_rejected_api_key_is_not_retried() {
        let (url, calls) = backend(|_, _, _| (401, "unauthorized".into())).await;
        let client = OctiClient::new(
            &url,
            AuthConfig {
                api_key: Some("octi_bad".into()),
                ..AuthConfig::default()
            },
        );
        let err = client.get("/api/models").await.expect_err("401");
        assert!(err.to_string().contains("failed: 401 unauthorized"));
        assert_eq!(calls.lock().expect("calls").len(), 1);
    }

    #[tokio::test]
    async fn login_failures_do_not_echo_credentials() {
        let (url, _) = backend(|_, _, _| (401, r#"{"error":"bad password secret"}"#.into())).await;
        let err = OctiClient::new(&url, credentials())
            .get("/api/models")
            .await
            .expect_err("login fails");
        assert_eq!(err.to_string(), "Login failed: 401");
    }

    #[tokio::test]
    async fn sends_idempotency_keys_and_surfaces_409_bodies() {
        let (url, calls) = backend(|path, _, _| {
            if path == "/api/tools/tasks/tools/create_task/execute" {
                (
                    409,
                    r#"{"code":"idempotency_in_progress","sessionId":"s9"}"#.into(),
                )
            } else {
                (200, r#"{"id":"sess"}"#.into())
            }
        })
        .await;
        let client = OctiClient::new(&url, AuthConfig::default());
        client
            .create_session("mcp", "MCP agent", None, Some("k1"))
            .await
            .expect("session");
        client
            .create_session("mcp", "MCP agent", None, None)
            .await
            .expect("session");
        let err = client
            .execute_tool("tasks", "create_task", Map::new(), Some("k2"))
            .await
            .expect_err("409");
        assert!(
            matches!(err, ClientError::Api { status: 409, ref body, .. } if body["sessionId"] == "s9")
        );
        let keys: Vec<_> = calls
            .lock()
            .expect("calls")
            .iter()
            .map(|c| c.2.clone())
            .collect();
        assert_eq!(keys, [Some("k1:session".into()), None, Some("k2".into())]);
    }

    #[test]
    fn javascript_value_helpers() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(1_795_577_340_500), "mwvkdyz8");
        assert_eq!(js_string(None), "undefined");
        assert_eq!(js_string(Some(&json!("x"))), "x");
        assert_eq!(js_string(Some(&json!(3))), "3");
        assert!(!truthy(&json!("")) && truthy(&json!("a")) && !truthy(&json!(0)));
    }
}
