//! `POST /v1/push`: FCM HTTP v1 sends to the official mobile app with the
//! relay's service account (`FCM_SERVICE_ACCOUNT_FILE`), on an instance's
//! behalf. Device tokens, titles and bodies are never logged.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Error, Instance, Relay};

/// Pushes an instance may send per hour; `limits.push_per_hour` overrides it.
pub const DEFAULT_PUSH_PER_HOUR: i64 = 300;
const MAX_TITLE: usize = 200;
const MAX_BODY: usize = 1000;
const MAX_DATA: usize = 3 * 1024;
const HOUR: Duration = Duration::from_hours(1);
const TIMEOUT: Duration = Duration::from_secs(15);

/// The relay's FCM sender.
pub struct Push {
    client_email: String,
    private_key: String,
    project_id: String,
    token_uri: String,
    /// `https://fcm.googleapis.com`; a fake in tests.
    fcm_base: String,
    http: reqwest::Client,
    access: tokio::sync::Mutex<Option<(String, Instant)>>,
    // ponytail: in-memory fixed hourly window per instance, reset on restart
    // and per process; move to a counter column if the relay runs replicas.
    sent: Mutex<HashMap<String, (Instant, i64)>>,
}

impl Push {
    /// Reads a Google service-account JSON file.
    ///
    /// # Errors
    /// Unreadable file or a key without `client_email`, `private_key` or `project_id`.
    pub fn from_file(path: &str) -> anyhow::Result<Self> {
        let sa: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        Self::new(&sa, "https://fcm.googleapis.com")
    }

    /// # Errors
    /// A field is missing.
    pub fn new(sa: &Value, fcm_base: &str) -> anyhow::Result<Self> {
        let field = |k: &str| {
            sa[k]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("service account has no {k}"))
        };
        Ok(Self {
            client_email: field("client_email")?,
            private_key: field("private_key")?,
            project_id: field("project_id")?,
            token_uri: field("token_uri")
                .unwrap_or_else(|_| "https://oauth2.googleapis.com/token".into()),
            fcm_base: fcm_base.trim_end_matches('/').to_owned(),
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .build()
                .unwrap_or_default(),
            access: tokio::sync::Mutex::new(None),
            sent: Mutex::new(HashMap::new()),
        })
    }

    /// A cached OAuth access token, minted again 5 minutes before it expires.
    async fn access_token(&self) -> Result<String, String> {
        let mut cached = self.access.lock().await;
        if let Some((t, until)) = cached.as_ref()
            && Instant::now() < *until
        {
            return Ok(t.clone());
        }
        let (token, ttl) = self.mint().await?;
        *cached = Some((
            token.clone(),
            Instant::now() + Duration::from_secs(ttl.saturating_sub(300)),
        ));
        Ok(token)
    }

    // ponytail: copy of octipus-api's `mint_vertex_token` (health_checker.rs)
    // with the FCM scope, because the relay must not depend on octipus-api;
    // share it once a small common crate exists for both.
    async fn mint(&self) -> Result<(String, u64), String> {
        let iat = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs();
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let claims = URL_SAFE_NO_PAD.encode(
            json!({ "iss": self.client_email,
                "scope": "https://www.googleapis.com/auth/firebase.messaging",
                "aud": self.token_uri, "iat": iat, "exp": iat + 3600 })
            .to_string(),
        );
        let input = format!("{header}.{claims}");
        let b64: String = self
            .private_key
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect();
        let der = STANDARD.decode(b64.trim()).map_err(|e| e.to_string())?;
        let key = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|e| e.to_string())?;
        let mut sig = vec![0; key.public().modulus_len()];
        key.sign(
            &ring::signature::RSA_PKCS1_SHA256,
            &ring::rand::SystemRandom::new(),
            input.as_bytes(),
            &mut sig,
        )
        .map_err(|e| e.to_string())?;
        let assertion = format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig));
        let res = self
            .http
            .post(&self.token_uri)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("token mint answered {}", res.status()));
        }
        let body: Value = res.json().await.map_err(|e| e.to_string())?;
        let token = body["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("token response has no access_token")?;
        Ok((
            token.to_owned(),
            body["expires_in"].as_u64().unwrap_or(3600),
        ))
    }

    /// Counts one push against the instance's hourly budget; `false` when spent.
    fn take(&self, instance: &str, per_hour: i64) -> bool {
        let mut sent = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        sent.retain(|_, (start, _)| now.duration_since(*start) < HOUR);
        let (_, n) = sent.entry(instance.to_owned()).or_insert((now, 0));
        if *n >= per_hour {
            return false;
        }
        *n += 1;
        true
    }
}

#[derive(Deserialize)]
pub(crate) struct PushBody {
    token: String,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    data: HashMap<String, String>,
}

fn answer(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

pub(crate) async fn send(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
    Json(b): Json<PushBody>,
) -> Result<Response, Error> {
    let Some(push) = relay.push.as_deref() else {
        return Err(Error::NotFound("push is not configured on this relay"));
    };
    if b.token.is_empty() || b.token.len() > 4096 || b.title.is_empty() {
        return Err(Error::BadRequest("token and title are required"));
    }
    let data_len: usize = b.data.iter().map(|(k, v)| k.len() + v.len()).sum();
    if b.title.chars().count() > MAX_TITLE
        || b.body.chars().count() > MAX_BODY
        || data_len > MAX_DATA
    {
        return Ok(answer(
            StatusCode::PAYLOAD_TOO_LARGE,
            "title ≤ 200 characters, body ≤ 1000, data ≤ 3 KiB",
        ));
    }
    let per_hour: i64 = sqlx::query_scalar(
        "SELECT COALESCE((limits->>'push_per_hour')::bigint, $2) FROM instances WHERE id = $1::uuid",
    )
    .bind(&i.id)
    .bind(DEFAULT_PUSH_PER_HOUR)
    .fetch_one(&relay.db)
    .await?;
    if !push.take(&i.id, per_hour) {
        tracing::warn!(instance_id = %i.id, "push limit reached");
        return Err(Error::TooMany("push limit per hour reached"));
    }
    let access = match push.access_token().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "FCM: cannot mint an access token");
            return Ok(answer(StatusCode::BAD_GATEWAY, "FCM authentication failed"));
        }
    };
    let mut notification = json!({ "title": b.title });
    if !b.body.is_empty() {
        notification["body"] = b.body.into();
    }
    let message = json!({ "message": {
        "token": b.token, "notification": notification, "data": b.data,
        "android": { "priority": "high" },
        "apns": { "payload": { "aps": { "sound": "default", "interruption-level": "time-sensitive" } } },
    }});
    let res = push
        .http
        .post(format!(
            "{}/v1/projects/{}/messages:send",
            push.fcm_base, push.project_id
        ))
        .bearer_auth(access)
        .json(&message)
        .send()
        .await;
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(instance_id = %i.id, error = %e.without_url(), "FCM unreachable");
            return Ok(answer(StatusCode::BAD_GATEWAY, "FCM unreachable"));
        }
    };
    let status = res.status();
    if status.is_success() {
        return Ok(Json(json!({ "ok": true })).into_response());
    }
    if status == StatusCode::UNAUTHORIZED {
        *push.access.lock().await = None;
    }
    let detail: Value = res.json().await.unwrap_or_default();
    let gone = status == StatusCode::NOT_FOUND
        || detail["error"]["status"] == "NOT_FOUND"
        || detail["error"]["details"]
            .as_array()
            .is_some_and(|d| d.iter().any(|d| d["errorCode"] == "UNREGISTERED"));
    if gone {
        tracing::info!(instance_id = %i.id, "push token unregistered");
        return Ok(Json(json!({ "unregistered": true })).into_response());
    }
    tracing::warn!(instance_id = %i.id, status = status.as_u16(), "FCM send rejected");
    Ok((
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": "FCM rejected the push", "fcm_status": status.as_u16() })),
    )
        .into_response())
}
