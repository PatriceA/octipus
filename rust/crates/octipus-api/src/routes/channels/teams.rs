//! The Microsoft Teams adapter (src/channels/teams/index.ts) over the Bot
//! Framework REST protocol, without botbuilder:
//!
//! - **Inbound auth** (`CloudAdapter.processActivity` with
//!   `ConfigurationBotFrameworkAuthentication`): `Authorization: Bearer <jwt>`
//!   signed RS256 by a key of the Bot Framework `OpenID` metadata (endorsing the
//!   activity's `channelId`), issuer `https://api.botframework.com`, audience
//!   the app id, 5 minutes of clock skew, and its `serviceurl` claim equal to
//!   the activity's `serviceUrl`. A refused token, or a webhook while the
//!   adapter is not connected (no app password), is Node's 500.
//! - **Outbound**: a client-credentials token for
//!   `https://api.botframework.com/.default` (tenant `teams.tenantId`, else
//!   `botframework.com`), cached until 5 minutes before it expires, then
//!   `POST {serviceUrl}/v3/conversations/{id}/activities[/{replyToId}]`.
//! - **Conversation references** are kept in `kv_store` under
//!   `teams:convref:<conversationId>` and loaded once per process
//!   (`ensureReferencesLoaded`); `resolveTarget` reads them through
//!   [`personal_conversations_for`], [`personal_conversation_user`] and
//!   [`has_conversation`].
//!
//! Deviations: Bot Framework Emulator and skill tokens are refused (only
//! channel tokens are accepted), and only RS256 is accepted (Bot Framework
//! signs with it). A body that is not JSON is the 500 of a failed turn.
//!
//! Group chats and team channels follow the group-channel rules ([`group`]),
//! and reactions on bot replies there are group feedback.
//!
//! Not ported (row f3d28736): a private hint opens no new 1:1 chat
//! (`createConversationAsync`); it goes to a stored 1:1 chat, else in place.
//! Attachments in and out need the shared inbound media path (`Inbound` /
//! `Outbound` carry text only).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, RwLock, Weak};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::inbound::{self, Inbound};
use super::registry::{Channel, Outbound};
use crate::AppState;

#[path = "teams_group.rs"]
mod group;

const CONVREF_PREFIX: &str = "teams:convref:";
const OPENID: &str = "https://login.botframework.com/v1/.well-known/openidconfiguration";
const LOGIN: &str = "https://login.microsoftonline.com";
const ISSUER: &str = "https://api.botframework.com";
const SCOPE: &str = "https://api.botframework.com/.default";
const CLOCK_SKEW_SECS: u32 = 300;
const KEYS_TTL: Duration = Duration::from_hours(24);
const TOKEN_MARGIN: Duration = Duration::from_mins(5);
const SORRY: &str = "Sorry, an error occurred. Please try again.";
const WELCOME: &str = "Welcome! Send me `link` to get a code, then enter it in the Octipus web app under Settings → Channels.";

/// `conversationReferences` of the `teamsChannel` singleton.
static REFS: LazyLock<RwLock<HashMap<String, Value>>> = LazyLock::new(RwLock::default);
/// `referencesLoaded`: true once this process read `kv_store`.
static LOADED: tokio::sync::Mutex<bool> = tokio::sync::Mutex::const_new(false);

fn refs() -> std::sync::RwLockReadGuard<'static, HashMap<String, Value>> {
    REFS.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn remember(id: &str, reference: Value) {
    REFS.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id.to_owned(), reference);
}

/// `ensureReferencesLoaded`: the persisted references, once per process.
pub(crate) async fn ensure_loaded(db: &PgPool) {
    let mut loaded = LOADED.lock().await;
    if *loaded {
        return;
    }
    *loaded = true;
    let rows: Vec<(String, String)> =
        match sqlx::query_as("SELECT key, value FROM kv_store WHERE key LIKE 'teams:convref:%'")
            .fetch_all(db)
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(%err, "Could not load Teams conversation references");
                return;
            }
        };
    let mut map = REFS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (key, value) in rows {
        let id = &key[CONVREF_PREFIX.len()..];
        if map.contains_key(id) {
            continue;
        }
        match serde_json::from_str(&value) {
            Ok(v) => {
                map.insert(id.to_owned(), v);
            }
            Err(_) => {
                tracing::warn!(
                    conversation_id = id,
                    "Skipping unreadable Teams conversation reference"
                );
            }
        }
    }
}

/// `persistReference`.
async fn persist(db: &PgPool, id: &str, reference: &Value) {
    let done = sqlx::query(
        "INSERT INTO kv_store (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(format!("{CONVREF_PREFIX}{id}"))
    .bind(reference.to_string())
    .execute(db)
    .await;
    if let Err(err) = done {
        tracing::warn!(%err, conversation_id = id, "Could not persist Teams conversation reference");
    }
}

/// `hasConversation`.
pub(crate) fn has_conversation(id: &str) -> bool {
    refs().contains_key(id)
}

fn personal_user_of(reference: &Value) -> Option<String> {
    if reference
        .pointer("/conversation/conversationType")
        .and_then(Value::as_str)
        != Some("personal")
    {
        return None;
    }
    ["/user/aadObjectId", "/user/id"]
        .iter()
        .find_map(|p| {
            reference
                .pointer(p)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
}

/// `personalConversationUser`: the Teams user of a stored 1:1 conversation.
pub(crate) fn personal_conversation_user(id: &str) -> Option<String> {
    refs().get(id).and_then(personal_user_of)
}

/// `personalConversationsFor`: the stored 1:1 conversations with a Teams user.
pub(crate) fn personal_conversations_for(teams_user: &str) -> Vec<String> {
    refs()
        .iter()
        .filter(|(_, r)| personal_user_of(r).as_deref() == Some(teams_user))
        .map(|(id, _)| id.clone())
        .collect()
}

/// `conversationKind`.
fn kind_of(activity: &Value) -> &str {
    match activity
        .pointer("/conversation/conversationType")
        .and_then(Value::as_str)
    {
        Some(t @ ("channel" | "groupChat")) => t,
        _ => "personal",
    }
}

/// `splitConversationId`: `19:a@thread.tacv2;messageid=123` → base, root.
fn split_conversation_id(id: &str) -> (&str, Option<&str>) {
    id.rsplit_once(";messageid=")
        .filter(|(_, root)| !root.is_empty() && root.bytes().all(|b| b.is_ascii_digit()))
        .map_or((id, None), |(base, root)| (base, Some(root)))
}

/// `threadConversationId`.
fn thread_conversation_id(base: &str, thread: Option<&str>) -> String {
    match thread {
        Some(t) if t != super::MAIN_THREAD => format!("{base};messageid={t}"),
        _ => base.to_owned(),
    }
}

/// `encodeURIComponent`, as the connector client escapes path parameters.
fn encode_component(s: &str) -> String {
    s.bytes()
        .fold(String::with_capacity(s.len()), |mut out, b| {
            if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                out.push(char::from(b));
            } else {
                let _ = write!(out, "%{b:02X}");
            }
            out
        })
}

fn b64(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok()
}

pub(crate) struct Teams {
    app_id: String,
    password: Option<String>,
    tenant: Option<String>,
    openid: String,
    login: String,
    http: reqwest::Client,
    keys: tokio::sync::Mutex<Option<(Instant, Vec<Value>)>>,
    token: tokio::sync::Mutex<Option<(Instant, String)>>,
    state: Weak<AppState>,
    me: Weak<Self>,
    /// Display names of the users seen in group chats (`accounts`).
    names: std::sync::Mutex<HashMap<String, String>>,
    /// The group chats and team channels seen (`groupConversations`).
    groups: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl Teams {
    /// `openid` / `login` override the Microsoft endpoints (tests).
    pub(crate) fn new(
        app_id: String,
        password: Option<String>,
        tenant: Option<String>,
        endpoints: Option<(String, String)>,
        state: Weak<AppState>,
    ) -> Arc<Self> {
        let (openid, login) = endpoints.unwrap_or_else(|| (OPENID.into(), LOGIN.into()));
        let password = password.filter(|p| !p.is_empty());
        if password.is_none() {
            tracing::warn!("Teams credentials not configured");
        }
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            app_id,
            password,
            tenant: tenant.filter(|t| !t.is_empty()),
            openid,
            login,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            keys: tokio::sync::Mutex::default(),
            token: tokio::sync::Mutex::default(),
            state,
            names: std::sync::Mutex::default(),
            groups: std::sync::Mutex::default(),
        })
    }

    fn name_of(&self, user: &str) -> Option<String> {
        self.names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(user)
            .cloned()
    }

    fn remember_name(&self, user: &str, name: &str) {
        let mut names = self
            .names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // ponytail: Node evicts the oldest past 5 000 (LRU); a full reset bounds it.
        if names.len() >= 5_000 && !names.contains_key(user) {
            names.clear();
        }
        names.insert(user.to_owned(), name.to_owned());
    }

    /// `sendDirect`: a message in one of the user's stored 1:1 chats.
    async fn send_direct(&self, user: &str, text: &str) -> bool {
        for conv in personal_conversations_for(user) {
            let out = Outbound {
                content: text.into(),
                thread_id: None,
                reply_to: None,
                attachments: Vec::new(),
            };
            match self.send(&conv, &out).await {
                Ok(_) => return true,
                Err(err) => tracing::warn!(%err, conversation = %conv, "Teams 1:1 message failed"),
            }
        }
        false
    }

    /// `groupConversations.add` / `.delete`.
    fn mark_group(&self, chat: &str, seen: bool) {
        let mut groups = self
            .groups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen {
            groups.insert(chat.to_owned());
        } else {
            groups.remove(chat);
        }
    }

    async fn get_json(&self, url: &str) -> Result<Value, String> {
        let res = self.http.get(url).send().await.map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("{url}: {}", res.status().as_u16()));
        }
        res.json().await.map_err(|e| e.to_string())
    }

    /// The `OpenID` signing keys, refreshed daily or when `kid` is unknown.
    async fn key(&self, kid: &str) -> Result<Value, String> {
        let mut cache = self.keys.lock().await;
        for fresh in [false, true] {
            let stale = cache.as_ref().is_none_or(|(at, _)| at.elapsed() > KEYS_TTL);
            if fresh || stale {
                let meta = self.get_json(&self.openid).await?;
                let uri = meta
                    .get("jwks_uri")
                    .and_then(Value::as_str)
                    .ok_or("OpenID metadata has no jwks_uri")?;
                let jwks = self.get_json(uri).await?;
                let keys = jwks
                    .get("keys")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                *cache = Some((Instant::now(), keys));
            }
            if let Some(k) = cache.as_ref().and_then(|(_, ks)| {
                ks.iter()
                    .find(|k| k.get("kid").and_then(Value::as_str) == Some(kid))
            }) {
                return Ok(k.clone());
            }
        }
        Err(format!("Signing Key could not be retrieved: {kid}"))
    }

    /// `JwtTokenValidation.authenticateRequest` for a channel token.
    async fn authenticate(&self, header: &str, activity: &Value) -> Result<(), String> {
        let token = header
            .strip_prefix("Bearer ")
            .ok_or("Unauthorized Access. Request is not authorized")?;
        let mut parts = token.split('.');
        let (Some(head_b64), Some(body_b64), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("malformed token".into());
        };
        let head: Value = b64(head_b64)
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or("malformed token header")?;
        let claims: Value = b64(body_b64)
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or("malformed token payload")?;
        let sig = b64(sig_b64).ok_or("malformed token signature")?;
        // ponytail: RS256 only; Bot Framework signs channel tokens with it. Add RS384/512 if a channel ever does not.
        if head.get("alg").and_then(Value::as_str) != Some("RS256") {
            return Err("Unsupported token algorithm".into());
        }
        let kid = head
            .get("kid")
            .and_then(Value::as_str)
            .ok_or("token has no kid")?;
        let key = self.key(kid).await?;
        let channel = activity.get("channelId").and_then(Value::as_str);
        if let (Some(list), Some(channel)) =
            (key.get("endorsements").and_then(Value::as_array), channel)
            && !list.iter().any(|x| x.as_str() == Some(channel))
        {
            return Err(format!(
                "Could not validate endorsement for key: {kid} with endorsements: {channel}"
            ));
        }
        let modulus = key
            .get("n")
            .and_then(Value::as_str)
            .and_then(b64)
            .ok_or("signing key has no modulus")?;
        let exponent = key
            .get("e")
            .and_then(Value::as_str)
            .and_then(b64)
            .ok_or("signing key has no exponent")?;
        ring::signature::RsaPublicKeyComponents {
            n: modulus,
            e: exponent,
        }
        .verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            format!("{head_b64}.{body_b64}").as_bytes(),
            &sig,
        )
        .map_err(|_| "invalid signature")?;
        if claims.get("iss").and_then(Value::as_str) != Some(ISSUER) {
            return Err("jwt issuer invalid".into());
        }
        let aud_ok = match claims.get("aud") {
            Some(Value::String(a)) => *a == self.app_id,
            Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(self.app_id.as_str())),
            _ => false,
        };
        if !aud_ok {
            return Err("jwt audience invalid".into());
        }
        #[allow(clippy::cast_precision_loss)]
        let now = chrono::Utc::now().timestamp() as f64;
        let skew = f64::from(CLOCK_SKEW_SECS);
        let at = |k: &str| claims.get(k).and_then(Value::as_f64);
        if at("exp").is_some_and(|exp| now - skew >= exp) {
            return Err("jwt expired".into());
        }
        if at("nbf").is_some_and(|nbf| now + skew <= nbf) {
            return Err("jwt not active".into());
        }
        if claims.get("serviceurl").and_then(Value::as_str)
            != activity.get("serviceUrl").and_then(Value::as_str)
        {
            return Err("Unauthorized. ServiceUrl claim do not match.".into());
        }
        Ok(())
    }

    /// A Bot Framework connector token (`MicrosoftAppCredentials`).
    async fn bearer(&self) -> Result<String, String> {
        let password = self
            .password
            .as_deref()
            .ok_or("Teams adapter not connected")?;
        let mut cache = self.token.lock().await;
        if let Some((until, t)) = cache.as_ref()
            && Instant::now() < *until
        {
            return Ok(t.clone());
        }
        let tenant = self.tenant.as_deref().unwrap_or("botframework.com");
        let res = self
            .http
            .post(format!("{}/{tenant}/oauth2/v2.0/token", self.login))
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", self.app_id.as_str()),
                ("client_secret", password),
                ("scope", SCOPE),
            ])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = res.status();
        // The body of a refused token request can echo the client id; only its status is kept.
        if !status.is_success() {
            return Err(format!("Teams token request failed: {}", status.as_u16()));
        }
        let v: Value = res.json().await.map_err(|e| e.to_string())?;
        let t = v
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or("Teams token response has no access_token")?;
        let ttl = v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
        let until = Instant::now() + Duration::from_secs(ttl).saturating_sub(TOKEN_MARGIN);
        *cache = Some((until, t.to_owned()));
        Ok(t.to_owned())
    }

    /// `context.sendActivity` on a stored reference: the activity's id.
    async fn post(
        &self,
        reference: &Value,
        conversation: &str,
        mut activity: Value,
        reply_to: Option<&str>,
    ) -> Result<String, String> {
        let token = self.bearer().await?;
        let service = reference
            .get("serviceUrl")
            .and_then(Value::as_str)
            .ok_or("conversation reference has no serviceUrl")?;
        let mut conv = reference
            .get("conversation")
            .cloned()
            .unwrap_or_else(|| json!({}));
        conv["id"] = json!(conversation);
        activity["from"] = reference.get("bot").cloned().unwrap_or(Value::Null);
        activity["recipient"] = reference.get("user").cloned().unwrap_or(Value::Null);
        activity["conversation"] = conv;
        activity["channelId"] = reference.get("channelId").cloned().unwrap_or(Value::Null);
        activity["serviceUrl"] = json!(service);
        let reply_to = reply_to.or_else(|| reference.get("activityId").and_then(Value::as_str));
        let mut url = format!(
            "{}/v3/conversations/{}/activities",
            service.trim_end_matches('/'),
            encode_component(conversation)
        );
        if let Some(r) = reply_to {
            activity["replyToId"] = json!(r);
            url = format!("{url}/{}", encode_component(r));
        }
        let res = self
            .http
            .post(url)
            .bearer_auth(token)
            .json(&activity)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = res.status();
        if !status.is_success() {
            return Err(format!("Teams connector error: {}", status.as_u16()));
        }
        let v: Value = res.json().await.unwrap_or(Value::Null);
        Ok(v.get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    /// A reply in the turn of `activity` (its own reference).
    async fn reply(&self, activity: &Value, reference: &Value, text: &str) -> Result<(), String> {
        let conv = activity
            .pointer("/conversation/id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        self.post(reference, conv, message(text), None)
            .await
            .map(drop)
    }

    /// `handleActivity`: store the reference, then the turn.
    async fn turn(self: Arc<Self>, activity: &Value) -> Result<(), String> {
        let state = self.state.upgrade().ok_or("the server is shutting down")?;
        let db = state.db().map_err(|e| e.to_string())?.clone();
        let conv = activity
            .pointer("/conversation/id")
            .and_then(Value::as_str)
            .ok_or("activity has no conversation id")?;
        let reference = json!({
            "activityId": activity.get("id"),
            "user": activity.get("from"),
            "bot": activity.get("recipient"),
            "conversation": activity.get("conversation"),
            "channelId": activity.get("channelId"),
            "serviceUrl": activity.get("serviceUrl"),
        });
        remember(conv, reference.clone());
        persist(&db, conv, &reference).await;
        if let (base, Some(_)) = split_conversation_id(conv) {
            let mut r = reference.clone();
            r["conversation"]["id"] = json!(base);
            remember(base, r.clone());
            persist(&db, base, &r).await;
        }
        match activity.get("type").and_then(Value::as_str) {
            Some("message") => self.message(&state, &db, activity, &reference).await,
            Some("conversationUpdate") => {
                if kind_of(activity) != "personal" {
                    return Ok(());
                }
                let bot = activity.pointer("/recipient/id");
                for m in activity
                    .get("membersAdded")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if m.get("id") != bot {
                        self.reply(activity, &reference, inbound::HELLO).await?;
                    }
                }
                Ok(())
            }
            Some("messageReaction") => {
                tokio::spawn(group::reaction(self, state, activity.clone()));
                Ok(())
            }
            other => {
                tracing::debug!(r#type = ?other, "Unhandled Teams activity type");
                Ok(())
            }
        }
    }

    /// `handleMessage` for a 1:1 chat.
    async fn message(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        db: &PgPool,
        activity: &Value,
        reference: &Value,
    ) -> Result<(), String> {
        // Group chats and team channels follow the group-channel rules:
        // silent unless enrolled and addressed. Only 1:1 chats go on below.
        if kind_of(activity) != "personal" {
            tokio::spawn(group::handle(
                Arc::clone(self),
                Arc::clone(state),
                activity.clone(),
            ));
            return Ok(());
        }
        let s = |p: &str| {
            activity
                .pointer(p)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        let teams_user = s("/from/aadObjectId")
            .or_else(|| s("/from/id"))
            .ok_or("activity has no sender")?
            .to_owned();
        let name = s("/from/name");
        let raw = activity
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let t = raw.trim();
        if t.strip_prefix('/')
            .unwrap_or(t)
            .eq_ignore_ascii_case("link")
        {
            let code = inbound::link_code(db, "teams", &teams_user, name).await?;
            let text = format!(
                "Your link code: **{code}**\n\nEnter it in the Octipus web app under Settings → Channels within 15 minutes."
            );
            return self.reply(activity, reference, &text).await;
        }
        let Some(user) = inbound::find_user(db, "teams", &teams_user)
            .await
            .map_err(|e| e.to_string())?
        else {
            tracing::info!(teams_user, "New Teams user - needs linking");
            return self.reply(activity, reference, WELCOME).await;
        };
        let text = strip_mentions(activity, raw);
        let me: Arc<dyn Channel> = self.clone();
        let msg = Inbound {
            chat: s("/conversation/id").unwrap_or_default().to_owned(),
            user,
            text,
            message_id: s("/id").map(str::to_owned),
            // ponytail: Teams files stay out of the turn (KI #68 covers
            // Telegram, WhatsApp and Slack); add with the Teams media download.
            attachments: Vec::new(),
        };
        tokio::spawn(inbound::route(Arc::clone(state), me, msg));
        Ok(())
    }
}

/// `MessageFactory.text`.
fn message(text: &str) -> Value {
    json!({ "type": "message", "text": text, "inputHint": "acceptingInput" })
}

/// The bot's own mentions removed (`text.replace(entity.text, '').trim()`).
fn strip_mentions(activity: &Value, raw: &str) -> String {
    let bot = activity.pointer("/recipient/id");
    let mut text = raw.to_owned();
    for e in activity
        .get("entities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if e.get("type").and_then(Value::as_str) == Some("mention")
            && e.pointer("/mentioned/id") == bot
        {
            let m = e.get("text").and_then(Value::as_str).unwrap_or_default();
            text.replacen(m, "", 1).trim().clone_into(&mut text);
        }
    }
    text
}

impl Channel for Teams {
    fn kind(&self) -> &'static str {
        "teams"
    }
    fn name(&self) -> &'static str {
        "Microsoft Teams"
    }
    fn connected(&self) -> bool {
        self.password.is_some()
    }

    fn webhook<'a>(&'a self, headers: &'a HeaderMap, body: Bytes) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            let fail = |err: &str| {
                tracing::error!(error = err, "Failed to process Teams webhook activity");
                super::text(500, "Internal Server Error")
            };
            let Some(me) = self.me.upgrade() else {
                return fail("Teams adapter not connected");
            };
            if self.password.is_none() {
                return fail("Teams adapter not connected");
            }
            let Ok(activity) = serde_json::from_slice::<Value>(&body) else {
                return fail("body is not an activity");
            };
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if let Err(err) = self.authenticate(auth, &activity).await {
                return fail(&err);
            }
            if let Err(err) = Arc::clone(&me).turn(&activity).await {
                // `onTurnError`: tell the chat; a failed apology fails the request.
                tracing::error!(error = %err, "Teams adapter error");
                let reference = activity
                    .pointer("/conversation/id")
                    .and_then(Value::as_str)
                    .and_then(|c| refs().get(c).cloned());
                let Some(reference) = reference else {
                    return fail(&err);
                };
                if let Err(e) = self.reply(&activity, &reference, SORRY).await {
                    return fail(&e);
                }
            }
            super::text(200, "OK")
        })
    }

    fn send<'a>(
        &'a self,
        channel_id: &'a str,
        msg: &'a Outbound,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            if self.password.is_none() {
                return Err("Teams adapter not connected".into());
            }
            let stored = refs()
                .get(channel_id)
                .cloned()
                .ok_or_else(|| format!("No conversation reference for channel: {channel_id}"))?;
            let in_channel = stored
                .pointer("/conversation/conversationType")
                .and_then(Value::as_str)
                == Some("channel");
            let conversation = match (&msg.thread_id, in_channel) {
                (Some(t), true) => thread_conversation_id(channel_id, Some(t)),
                _ => stored
                    .pointer("/conversation/id")
                    .and_then(Value::as_str)
                    .unwrap_or(channel_id)
                    .to_owned(),
            };
            let id = self
                .post(
                    &stored,
                    &conversation,
                    message(&msg.content),
                    msg.reply_to.as_deref(),
                )
                .await?;
            let group = self
                .groups
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(channel_id);
            if group && (msg.thread_id.is_some() || !in_channel) {
                // A question the bot answered is not "unanswered" (listen probe).
                super::group::record(
                    "teams",
                    channel_id,
                    msg.thread_id.as_deref().unwrap_or(super::MAIN_THREAD),
                    super::group::Buffered {
                        id: if id.is_empty() {
                            format!("sent-{}", chrono::Utc::now().timestamp_millis())
                        } else {
                            id.clone()
                        },
                        author: "Octipus".into(),
                        author_id: Some(super::group::BUFFER_BOT_ID.into()),
                        text: msg.content.clone(),
                        at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                        addressed: false,
                    },
                );
            }
            Ok(id)
        })
    }

    fn typing<'a>(&'a self, channel_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.password.is_none() {
                return;
            }
            let Some(stored) = refs().get(channel_id).cloned() else {
                return;
            };
            if stored
                .pointer("/conversation/conversationType")
                .and_then(Value::as_str)
                == Some("channel")
            {
                return;
            }
            let conv = stored
                .pointer("/conversation/id")
                .and_then(Value::as_str)
                .unwrap_or(channel_id)
                .to_owned();
            let _ = self
                .post(&stored, &conv, json!({ "type": "typing" }), None)
                .await;
        })
    }

    /// `disconnect()`: references are reloaded on the next connect.
    fn stop(&self) {
        REFS.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        if let Ok(mut l) = LOADED.try_lock() {
            *l = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Request, State};
    use axum::http::Uri;
    use base64::engine::general_purpose::STANDARD;
    use std::sync::Mutex;

    /// A throwaway 2048-bit RSA key (PKCS#8 DER) generated for these tests
    /// only; it signs the fake Bot Framework tokens.
    const TEST_ONLY_RSA_PKCS8: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7WXwyUFkfP1Yf3eD2bOEam0dpuRrVVUJOTOq7tzCMlAH5LjyroASOm9HFjhP906ALKPsvj745xlH9Jd3E01ZOPyjP4n4fKnfgtPFFCJbST0HNfn8zpeJmYV/SlWXPrXKW0poZApNmOjidbYcBDcUH+uqIo2OWbmhgoDtzL4iqJ4F6pezsYRle6eBszMUaLcebCqLIzugbkDWheTy2G3ekWcsQKaxTbNJ87aki4HqsITTFNuMRxiPgYpDAXk/cc/e/hGe9h39NfFOh025ywbzxxVZUfHVZV0sMSmxkpvEQjROXJKQ9Av8fDpuSbhvFwTigqErE8wEmQVdeM5g68G7hAgMBAAECggEAArltZennMd4g6Xu3fr3clB937WCktD92JF9X9nzWduTcFnyGo1RDXLOFXGMRhVpjdGYXKPzlHj/1B0JatDcChUbD2CoJ/XgHoDvhWkiisNI4Ob3CKcUawrRdyVkkzt1N0kWjugNgk1b7Zcam9Ov3VoNej7gYhaJ7YBRUaPti+F5uRsilw1NBLjPzvwvRj7TMElezNYTzc0fR0/LTQNmF3cjxPNCzlHHDjvhvatBWMz2brhx9AFAZQmFOPjzPhlUBOSdhyNOZZiXRbUeIQyx/2xLlwt32g+enjbFYFcuaIuYU9nw9Agmyw8xvd7D1R8N+nqXz4Aq234yqA+zbVOZJ5QKBgQD4xMFTpe0A6KMiYt5X1sHv0xs2DxiT47wUnL412qIHTCubn56lSQTcFlaY8o2BuBr6MpWMQLPCnnRfl6m61gtwlKnpCBr0MDXangfW2OU3j/Zy1SKQrE/9lPnG5P3+qteGS6jSQFxXZ53XpN3mNoMo5PoKJjZIo/M9/avnAQyqxwKBgQDAy6wKX7MWMKqvQ819xvOO8iu3nO0i/1hDdv1Ssm9Orv9wPlOVpDxxxWqiypTILUsEp4mrfLJTspnx4tkt1aUWkhyX50kGNne+1Mv74JLo41oUuBrupokxtFIMnQYtoQRL3dSaTqkgMiYEGG3VMqCLQy7Ii8Zp/+Cd63GYk/sxFwKBgDEiK0zqKLVVPWM9Q8z1jbhgaa9zq9cJ08v+aVMZq4bldHd4P01F7r/JabErtuc4BZwFAaSB4v89bJ60xcExJXFG64grIae5Henf7IxyqlMfC/4COqF4ZxQeqHawI7p447iSmPVt4M8il/pPhcRCYAVjtD7s7SvLte84ewtVGbthAoGBALUDhXgH+kEvWFJOOrWJAkyIG3u9nvho/hn5skbeuZsKu1JLcnbhSM8ZJ9HImoCH5hNsqdmUrmnfGqL89iQOn33dmXMV+H4Yzb0iVpMae1SlgYJKiR7gxZchUpf9JjvZHguNL3vhtvE/pGnb9eNiMVIPtfEdKyGC2QXsdS9oYUPpAoGAaWxKJBHWO2BFZrtIzJr4NX1so5hBUgY5nm/B8Ovlmwq124Vj7raW7yJJ8m6PurHgQrMyevJf4UldR5xt/DztnkpGOU0aZp6sbzeb+S5TOm9TpNOCA0LspUBg8oOIuLeiuHtsp2J1Pr2Nzi4mwWsUX7ZhkkTIwmlNyq4LtqE1tNo=";

    type Seen = Arc<Mutex<Vec<(String, String, Value)>>>;

    /// The fake Microsoft side: `OpenID` metadata, keys, token, connector.
    async fn fake(
        State((seen, jwk)): State<(Seen, Value)>,
        uri: Uri,
        req: Request,
    ) -> axum::Json<Value> {
        let path = uri.path().to_owned();
        let host = req
            .headers()
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let auth = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = axum::body::to_bytes(req.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        seen.lock().unwrap().push((path.clone(), auth, body));
        axum::Json(match path.as_str() {
            "/openid" => json!({ "jwks_uri": format!("http://{host}/keys") }),
            "/keys" => json!({ "keys": [jwk] }),
            p if p.ends_with("/oauth2/v2.0/token") => {
                json!({ "access_token": "fake-token", "expires_in": 3600 })
            }
            _ => json!({ "id": "sent-1" }),
        })
    }

    struct Rig {
        key: ring::signature::RsaKeyPair,
        base: String,
        seen: Seen,
    }

    impl Rig {
        async fn start() -> Self {
            let der = STANDARD.decode(TEST_ONLY_RSA_PKCS8).unwrap();
            let key = ring::signature::RsaKeyPair::from_pkcs8(&der).unwrap();
            let public = ring::signature::RsaPublicKeyComponents::<Vec<u8>>::from(key.public());
            let jwk = json!({
                "kty": "RSA", "kid": "k1", "endorsements": ["msteams"],
                "n": URL_SAFE_NO_PAD.encode(&public.n),
                "e": URL_SAFE_NO_PAD.encode(&public.e),
            });
            let seen = Seen::default();
            let app = axum::Router::new()
                .fallback(fake)
                .with_state((seen.clone(), jwk));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Self { key, base, seen }
        }

        fn jwt(&self, claims: &Value) -> String {
            let enc = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());
            let input = format!(
                "{}.{}",
                enc(&json!({ "alg": "RS256", "kid": "k1", "typ": "JWT" })),
                enc(claims)
            );
            let mut sig = vec![0; self.key.public().modulus_len()];
            self.key
                .sign(
                    &ring::signature::RSA_PKCS1_SHA256,
                    &ring::rand::SystemRandom::new(),
                    input.as_bytes(),
                    &mut sig,
                )
                .unwrap();
            format!("Bearer {input}.{}", URL_SAFE_NO_PAD.encode(sig))
        }

        fn claims(&self) -> Value {
            let now = chrono::Utc::now().timestamp();
            json!({ "iss": ISSUER, "aud": "app-1", "exp": now + 600, "nbf": now - 10, "serviceurl": self.service() })
        }

        fn service(&self) -> String {
            format!("{}/svc/", self.base)
        }

        fn connector_posts(&self) -> Vec<(String, String, Value)> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _, _)| p.starts_with("/svc/"))
                .cloned()
                .collect()
        }
    }

    fn state() -> Arc<AppState> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://x@127.0.0.1:1/x")
            .unwrap();
        Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_native(crate::pipeline::Native::new(
                    pool,
                    octipus_core::config::Env::new(),
                )),
        )
    }

    async fn post(t: &Teams, auth: Option<&str>, body: &Value) -> (u16, String) {
        let mut h = HeaderMap::new();
        if let Some(a) = auth {
            h.insert("authorization", a.parse().unwrap());
        }
        let r = t.webhook(&h, Bytes::from(body.to_string())).await;
        let status = r.status().as_u16();
        let bytes = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn conversation_ids_and_mentions() {
        assert_eq!(
            split_conversation_id("19:a@thread.tacv2;messageid=123"),
            ("19:a@thread.tacv2", Some("123"))
        );
        assert_eq!(
            split_conversation_id("19:a;messageid=x"),
            ("19:a;messageid=x", None)
        );
        assert_eq!(split_conversation_id("a:1"), ("a:1", None));
        assert_eq!(
            thread_conversation_id("19:a", Some("7")),
            "19:a;messageid=7"
        );
        assert_eq!(
            thread_conversation_id("19:a", Some(super::super::MAIN_THREAD)),
            "19:a"
        );
        assert_eq!(
            encode_component("19:a@t;messageid=1 x"),
            "19%3Aa%40t%3Bmessageid%3D1%20x"
        );
        let activity = json!({
            "recipient": { "id": "bot" },
            "entities": [
                { "type": "mention", "text": "<at>Octipus</at>", "mentioned": { "id": "bot" } },
                { "type": "mention", "text": "<at>Ann</at>", "mentioned": { "id": "ann" } },
            ],
        });
        assert_eq!(
            strip_mentions(&activity, "<at>Octipus</at> hi <at>Ann</at>"),
            "hi <at>Ann</at>"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn webhook_authenticates_and_replies_over_the_connector() {
        let rig = Rig::start().await;
        let st = state();
        let endpoints = Some((format!("{}/openid", rig.base), rig.base.clone()));
        let teams = Teams::new(
            "app-1".into(),
            Some("pw".into()),
            None,
            endpoints.clone(),
            Arc::downgrade(&st),
        );
        let update = json!({
            "type": "conversationUpdate", "id": "act-1", "channelId": "msteams", "serviceUrl": rig.service(),
            "from": { "id": "29:u", "aadObjectId": "aad-u" }, "recipient": { "id": "28:bot", "name": "Octipus" },
            "conversation": { "id": "a:conv-1", "conversationType": "personal" },
            "membersAdded": [{ "id": "28:bot" }, { "id": "29:u" }],
        });
        let good = rig.jwt(&rig.claims());
        assert_eq!(post(&teams, Some(&good), &update).await, (200, "OK".into()));
        let posts = rig.connector_posts();
        assert_eq!(posts.len(), 1, "one welcome for the one human member");
        let (path, auth, body) = &posts[0];
        assert_eq!(path, "/svc/v3/conversations/a%3Aconv-1/activities/act-1");
        assert_eq!(auth, "Bearer fake-token");
        assert_eq!(body["text"], inbound::HELLO);
        assert_eq!(body["from"]["id"], "28:bot");
        assert_eq!(body["recipient"]["id"], "29:u");
        assert!(rig.seen.lock().unwrap().iter().any(|(p, _, b)| p
            == "/botframework.com/oauth2/v2.0/token"
            && b.as_str().is_some_and(|f| {
                f.contains("scope=https%3A%2F%2Fapi.botframework.com%2F.default")
            })));
        // The reference is kept: resolveTarget maps the Teams user to it.
        assert_eq!(
            personal_conversation_user("a:conv-1").as_deref(),
            Some("aad-u")
        );
        assert_eq!(
            personal_conversations_for("aad-u"),
            vec!["a:conv-1".to_owned()]
        );
        assert!(!has_conversation("a:unknown"));

        // Every refused token is Node's 500, and nothing reaches the connector.
        let mut tampered = good.clone();
        tampered.insert(tampered.len() - 2, 'A');
        let mut refused = vec![None, Some("Basic x".to_owned()), Some(tampered)];
        for (claim, value) in [
            ("aud", json!("other-app")),
            ("iss", json!("https://evil.example")),
            ("exp", json!(chrono::Utc::now().timestamp() - 301)),
            ("nbf", json!(chrono::Utc::now().timestamp() + 301)),
            ("serviceurl", json!("https://other.example/")),
        ] {
            let mut c = rig.claims();
            c[claim] = value;
            refused.push(Some(rig.jwt(&c)));
        }
        for auth in &refused {
            assert_eq!(
                post(&teams, auth.as_deref(), &update).await,
                (500, "Internal Server Error".into()),
                "{auth:?}"
            );
        }
        let mut other_channel = update.clone();
        other_channel["channelId"] = json!("slack");
        assert_eq!(
            post(&teams, Some(&good), &other_channel).await.0,
            500,
            "key not endorsed for the channel"
        );
        assert_eq!(rig.connector_posts().len(), 1);

        // A thread reply in a team channel goes to `<channel>;messageid=<root>`; no typing there.
        remember(
            "19:ch@thread.tacv2",
            json!({
                "activityId": "9", "user": { "id": "29:u" }, "bot": { "id": "28:bot" }, "channelId": "msteams",
                "serviceUrl": rig.service(), "conversation": { "id": "19:ch@thread.tacv2", "conversationType": "channel" },
            }),
        );
        let out = Outbound {
            content: "done".into(),
            thread_id: Some("42".into()),
            reply_to: None,
            attachments: Vec::new(),
        };
        assert_eq!(
            teams.send("19:ch@thread.tacv2", &out).await.unwrap(),
            "sent-1"
        );
        teams.typing("19:ch@thread.tacv2").await;
        let posts = rig.connector_posts();
        assert_eq!(posts.len(), 2);
        assert_eq!(
            posts[1].0,
            "/svc/v3/conversations/19%3Ach%40thread.tacv2%3Bmessageid%3D42/activities/9"
        );
        assert_eq!(
            teams.send("nope", &Outbound::text("x")).await.unwrap_err(),
            "No conversation reference for channel: nope"
        );

        // Without an app password the adapter is registered but not connected.
        let bare = Teams::new(
            "app-1".into(),
            Some(String::new()),
            None,
            endpoints,
            Arc::downgrade(&st),
        );
        assert!(!bare.connected());
        assert_eq!(post(&bare, Some(&good), &update).await.0, 500);
        assert_eq!(
            bare.send("a:conv-1", &Outbound::text("x"))
                .await
                .unwrap_err(),
            "Teams adapter not connected"
        );
        assert_eq!(rig.connector_posts().len(), 2);
    }

    /// KI #68 listen delivery: the bot's post in a group conversation it has
    /// seen is kept in the thread's group buffer as the bot's (Node's
    /// `groupConversations`); a top-level team-channel post is not.
    #[tokio::test]
    async fn posts_in_a_seen_group_conversation_are_kept_as_the_bots() {
        let rig = Rig::start().await;
        let st = state();
        let endpoints = Some((format!("{}/openid", rig.base), rig.base.clone()));
        let teams = Teams::new(
            "app-1".into(),
            Some("pw".into()),
            None,
            endpoints,
            Arc::downgrade(&st),
        );
        let chat = "19:listen68@thread.tacv2";
        remember(
            chat,
            json!({
                "activityId": "9", "user": { "id": "29:u" }, "bot": { "id": "28:bot" }, "channelId": "msteams",
                "serviceUrl": rig.service(), "conversation": { "id": chat, "conversationType": "channel" },
            }),
        );
        let reply = Outbound {
            content: "the answer".into(),
            thread_id: Some("42".into()),
            reply_to: None,
            attachments: Vec::new(),
        };
        teams.send(chat, &reply).await.unwrap();
        assert!(super::super::group::messages("teams", chat, "42").is_empty());
        teams.mark_group(chat, true);
        teams.send(chat, &reply).await.unwrap();
        teams
            .send(chat, &Outbound::text("top level"))
            .await
            .unwrap();
        let kept = super::super::group::messages("teams", chat, "42");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(
            kept[0].author_id.as_deref(),
            Some(super::super::group::BUFFER_BOT_ID)
        );
        assert_eq!(kept[0].text, "the answer");
        assert!(super::super::group::messages("teams", chat, super::super::MAIN_THREAD).is_empty());
    }
}
