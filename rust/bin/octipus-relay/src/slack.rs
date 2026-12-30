//! The shared Slack app (docs/RELAY.md, "Slack"): one Slack app, installed by
//! OAuth into each workspace an install links. Events and slash commands
//! reach `/slack/events` and `/slack/commands`, signed with the app's signing
//! secret, and are queued as `slack` rows for the install the workspace is
//! linked to, shaped like Socket Mode envelopes so the adapter handles them
//! as before. The adapter's Web API calls go to `/slack/api/<method>` with
//! the install's relay token; the relay sends them on with the workspace's
//! bot token, which never leaves the relay and is stored AES-256-GCM
//! encrypted. Message text is never logged.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router, middleware};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{Error, Instance, Relay, hash, random_code};

/// How long a link from `POST /v1/slack/link-token` works.
pub const LINK_TTL_MINS: i32 = 15;
/// Signed requests older (or newer) than this are refused, as Slack advises.
const MAX_SKEW_SECS: u64 = 5 * 60;
/// File downloads passed on to the install.
const MAX_FILE: usize = 20 * 1024 * 1024;
/// Bot scopes the adapter needs (docs/CHANNELS.md, "Slack").
pub const SCOPES: &str = "channels:history,channels:read,chat:write,commands,files:read,files:write,groups:history,groups:read,im:history,im:read,mpim:history,mpim:read,reactions:read,users:read";
/// The event types the adapter handles; others are not queued.
const EVENTS: &[&str] = &["message", "reaction_added", "reaction_removed"];
/// The Web API methods the adapter calls; every other method is refused.
const METHODS: &[&str] = &[
    "auth.test",
    "users.info",
    "chat.postMessage",
    "chat.postEphemeral",
    "chat.getPermalink",
    "conversations.info",
    "conversations.history",
    "conversations.replies",
    "files.getUploadURLExternal",
    "files.completeUploadExternal",
];

/// The Slack app's credentials and the key the bot tokens are sealed with.
pub struct App {
    client_id: String,
    client_secret: String,
    signing: ring::hmac::Key,
    key: LessSafeKey,
    /// `https://slack.com` outside tests (`/api/…`, `/oauth/v2/authorize`).
    base: String,
    /// The only origin `/slack/file` fetches from: `https://files.slack.com`.
    files: reqwest::Url,
    http: reqwest::Client,
}

impl App {
    /// # Errors
    /// The key is not 32 bytes or `files` is no URL.
    pub fn new(
        client_id: String,
        client_secret: String,
        signing_secret: &str,
        key: &[u8],
        base: &str,
        files: &str,
    ) -> anyhow::Result<Self> {
        let key = UnboundKey::new(&AES_256_GCM, key)
            .map_err(|_| anyhow::anyhow!("the Slack token key must be 32 bytes"))?;
        Ok(Self {
            client_id,
            client_secret,
            signing: ring::hmac::Key::new(ring::hmac::HMAC_SHA256, signing_secret.as_bytes()),
            key: LessSafeKey::new(key),
            base: base.trim_end_matches('/').to_owned(),
            files: reqwest::Url::parse(files)?,
            // No redirects: a bot token must only go where it was sent.
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
        })
    }

    /// Nonce, then the token encrypted and tagged; bound to its team.
    fn seal(&self, team: &str, token: &str) -> Result<Vec<u8>, Error> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|e| Error::Internal(e.to_string()))?;
        let mut buf = token.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(team.as_bytes()),
                &mut buf,
            )
            .map_err(|_| Error::Internal("cannot seal the Slack token".into()))?;
        Ok([nonce.as_slice(), &buf].concat())
    }

    fn open(&self, team: &str, sealed: &[u8]) -> Result<String, Error> {
        let bad = || {
            Error::Internal("cannot open the Slack token (SLACK_TOKEN_KEY_FILE changed?)".into())
        };
        if sealed.len() < NONCE_LEN {
            return Err(bad());
        }
        let (nonce, sealed) = sealed.split_at(NONCE_LEN);
        let mut buf = sealed.to_vec();
        let plain = self
            .key
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce).map_err(|_| bad())?,
                Aad::from(team.as_bytes()),
                &mut buf,
            )
            .map_err(|_| bad())?;
        String::from_utf8(plain.to_vec()).map_err(|_| bad())
    }

    /// Slack's request signature: `v0=` HMAC-SHA256 of `v0:<ts>:<body>`
    /// with the signing secret, within [`MAX_SKEW_SECS`] of now.
    fn signed(&self, headers: &HeaderMap, body: &[u8]) -> bool {
        let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
        let (Some(ts), Some(sig)) = (h("x-slack-request-timestamp"), h("x-slack-signature")) else {
            return false;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if ts
            .parse::<u64>()
            .map_or(true, |t| t.abs_diff(now) > MAX_SKEW_SECS)
        {
            return false;
        }
        let Some(tag) = sig.strip_prefix("v0=").and_then(unhex) else {
            return false;
        };
        let mut msg = format!("v0:{ts}:").into_bytes();
        msg.extend_from_slice(body);
        // Constant-time comparison.
        ring::hmac::verify(&self.signing, &msg, &tag).is_ok()
    }

    fn redirect_uri(public: &str) -> String {
        format!("{public}/slack/oauth/callback")
    }
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// The routes, when the app is configured; without it they answer 404.
pub(crate) fn router(relay: &Relay) -> Option<Router> {
    relay.slack.as_ref()?;
    let authed = Router::new()
        .route("/v1/slack/link-token", post(link_token))
        .route("/v1/slack/team", delete(unlink))
        .route("/slack/api/{method}", post(api))
        .route("/slack/file", get(file))
        .route_layer(middleware::from_fn_with_state(relay.clone(), crate::auth));
    Some(
        Router::new()
            .route("/slack/install", get(install))
            .route("/slack/oauth/callback", get(callback))
            .route("/slack/events", post(events))
            .route("/slack/commands", post(commands))
            .merge(authed)
            .with_state(relay.clone()),
    )
}

fn app(relay: &Relay) -> Result<&App, Error> {
    relay
        .slack
        .as_deref()
        .ok_or(Error::NotFound("slack is off"))
}

// ── linking: one-use install link, OAuth v2 ─────────────────────────────

/// `POST /v1/slack/link-token` `{account?}`: a one-use install link that
/// links the workspace installing through it to the calling instance.
async fn link_token(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
    body: Bytes,
) -> Result<Json<Value>, Error> {
    app(&relay)?;
    let account = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|b| b["account"].as_str().map(|a| a.trim().to_owned()))
        .filter(|a| !a.is_empty());
    if account.as_ref().is_some_and(|a| a.chars().count() > 100) {
        return Err(Error::BadRequest("account: at most 100 characters"));
    }
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pending_links WHERE instance_id = $1::uuid AND expires_at > now()",
    )
    .bind(&i.id)
    .fetch_one(&relay.db)
    .await?;
    if live >= crate::telegram::MAX_PENDING_LINKS {
        return Err(Error::TooMany("too many open links; try again later"));
    }
    let token = random_code(16)?;
    let expires: String = sqlx::query_scalar(
        "INSERT INTO pending_links (token_hash, instance_id, kind, expires_at, account)
         VALUES ($1, $2::uuid, 'slack', now() + make_interval(mins => $3), $4)
         RETURNING to_json(expires_at)#>>'{}'",
    )
    .bind(hash(&token))
    .bind(&i.id)
    .bind(LINK_TTL_MINS)
    .bind(account)
    .fetch_one(&relay.db)
    .await?;
    Ok(Json(json!({
        "url": format!("{}/slack/install?token={token}", relay.public_url),
        "expires_at": expires,
    })))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// A small page; nothing in it runs and it cannot be framed (the install
/// page's button must not be clickjacked).
fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let mut r = (
        status,
        Html(format!(
            "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\"><title>{t}</title>\
             <body style=\"font-family:sans-serif;max-width:36rem;margin:3rem auto;padding:0 1rem\"><h1>{t}</h1>{body}</body>",
            t = escape(title)
        )),
    )
        .into_response();
    r.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        ),
    );
    r.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    r
}

fn expired() -> Response {
    page(
        StatusCode::GONE,
        "Link expired",
        "<p>This link expired or was used already. Create a new one in Octipus (Settings → Relay).</p>",
    )
}

#[derive(Deserialize)]
struct InstallQuery {
    token: String,
}

/// `GET /slack/install?token=…`: names the install and account, then sends
/// the browser to Slack's consent screen (a link sent to someone else
/// cannot install their workspace without them seeing whose it becomes).
async fn install(
    State(relay): State<Relay>,
    Query(q): Query<InstallQuery>,
) -> Result<Response, Error> {
    let app = app(&relay)?;
    let token = q.token.trim();
    let link: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT i.name, l.account FROM pending_links l JOIN instances i ON i.id = l.instance_id
         WHERE l.token_hash = $1 AND l.kind = 'slack' AND l.expires_at > now()
           AND i.disabled_at IS NULL",
    )
    .bind(hash(token))
    .fetch_optional(&relay.db)
    .await?;
    let Some((name, account)) = link else {
        return Ok(expired());
    };
    let params = serde_urlencoded::to_string([
        ("client_id", app.client_id.as_str()),
        ("scope", SCOPES),
        ("redirect_uri", &App::redirect_uri(&relay.public_url)),
        ("state", token),
    ])
    .map_err(|e| Error::Internal(e.to_string()))?;
    let url = format!("{}/oauth/v2/authorize?{params}", app.base);
    Ok(page(
        StatusCode::OK,
        "Link a Slack workspace",
        &format!(
            "<p>Add the Octipus app to a Slack workspace for the Octipus install <strong>{}</strong> (account {}).</p>\
             <p>Messages to the app in that workspace then reach this install. Only continue if you asked for this link.</p>\
             <p><a href=\"{}\">Continue to Slack</a></p>",
            escape(&name),
            escape(account.as_deref().unwrap_or("unknown")),
            escape(&url)
        ),
    ))
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// `GET /slack/oauth/callback`: exchanges the code, stores the sealed bot
/// token and links the team to the install that minted `state`.
async fn callback(
    State(relay): State<Relay>,
    Query(q): Query<CallbackQuery>,
) -> Result<Response, Error> {
    let app = app(&relay)?;
    if let Some(e) = q.error {
        return Ok(page(
            StatusCode::BAD_REQUEST,
            "Not linked",
            &format!("<p>Slack answered: {}. Nothing was linked.</p>", escape(&e)),
        ));
    }
    let (Some(code), Some(state)) = (q.code, q.state) else {
        return Ok(expired());
    };
    let (code, state) = (code.trim(), state.trim());
    let link: Option<(String, String)> = sqlx::query_as(
        "SELECT l.instance_id::text, i.name FROM pending_links l JOIN instances i ON i.id = l.instance_id
         WHERE l.token_hash = $1 AND l.kind = 'slack' AND l.expires_at > now()
           AND i.disabled_at IS NULL",
    )
    .bind(hash(state))
    .fetch_optional(&relay.db)
    .await?;
    let Some((instance, name)) = link else {
        return Ok(expired());
    };
    let v = match exchange(app, &relay.public_url, code).await? {
        Ok(v) => v,
        Err(refused) => return Ok(refused),
    };
    let (Some(token), Some(team)) = (
        v["access_token"].as_str(),
        v.pointer("/team/id").and_then(Value::as_str),
    ) else {
        return Err(Error::Internal(
            "oauth.v2.access without token or team".into(),
        ));
    };
    let team_name = v.pointer("/team/name").and_then(Value::as_str);
    let sealed = app.seal(team, token)?;
    // One transaction: the token is spent exactly when the team is linked.
    let mut tx = relay.db.begin().await?;
    // Concurrent callbacks for the same install or team wait for each other
    // (a row lock cannot lock a team that has no row yet). Always install,
    // then team: no lock cycle.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('slack:' || $1)), pg_advisory_xact_lock(hashtext('slack:' || $2))")
        .bind(&instance)
        .bind(team)
        .execute(&mut *tx)
        .await?;
    let linked: Option<String> =
        sqlx::query_scalar("SELECT instance_id::text FROM slack_teams WHERE team_id = $1")
            .bind(team)
            .fetch_optional(&mut *tx)
            .await?;
    if linked.is_some_and(|o| o != instance) {
        return Ok(page(
            StatusCode::CONFLICT,
            "Not linked",
            "<p>This Slack workspace is linked to another Octipus install. Unlink it there first (Settings → Relay), then open a new link.</p>",
        ));
    }
    let spent = sqlx::query("DELETE FROM pending_links WHERE token_hash = $1")
        .bind(hash(state))
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if spent == 0 {
        return Ok(expired());
    }
    // One workspace per install: linking another replaces the old one.
    let replaced: Option<(String, Vec<u8>)> = sqlx::query_as(
        "DELETE FROM slack_teams WHERE instance_id = $1::uuid AND team_id <> $2
         RETURNING team_id, bot_token",
    )
    .bind(&instance)
    .bind(team)
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO slack_teams (team_id, instance_id, team_name, bot_token)
         VALUES ($1, $2::uuid, $3, $4)
         ON CONFLICT (team_id) DO UPDATE SET team_name = EXCLUDED.team_name, bot_token = EXCLUDED.bot_token",
    )
    .bind(team)
    .bind(&instance)
    .bind(team_name)
    .bind(sealed)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(instance_id = %instance, "slack workspace linked");
    if let Some((old, sealed)) = replaced {
        uninstall(app, &instance, &old, &sealed).await;
    }
    Ok(page(
        StatusCode::OK,
        "Slack workspace linked",
        &format!(
            "<p>The workspace <strong>{}</strong> is linked to the Octipus install <strong>{}</strong>. You can close this tab.</p>\
             <p>Each Slack user still links their own account: send <code>link</code> to the app in Slack.</p>",
            escape(team_name.unwrap_or(team)),
            escape(&name)
        ),
    ))
}

/// `oauth.v2.access`: Slack's answer, or the page that says why not.
async fn exchange(app: &App, public: &str, code: &str) -> Result<Result<Value, Response>, Error> {
    let failed =
        |e: reqwest::Error| Error::Internal(format!("Slack oauth.v2.access: {}", e.without_url()));
    let v: Value = app
        .http
        .post(format!("{}/api/oauth.v2.access", app.base))
        .form(&[
            ("client_id", app.client_id.as_str()),
            ("client_secret", &app.client_secret),
            ("code", code),
            ("redirect_uri", &App::redirect_uri(public)),
        ])
        .send()
        .await
        .map_err(failed)?
        .json()
        .await
        .map_err(failed)?;
    let refuse = |why: &str| {
        Err(page(
            StatusCode::BAD_REQUEST,
            "Not linked",
            &format!("<p>{why}</p>"),
        ))
    };
    if v["ok"] != true
        || !v["access_token"].is_string()
        || !v.pointer("/team/id").is_some_and(Value::is_string)
    {
        let why = escape(v["error"].as_str().unwrap_or("no bot token"));
        return Ok(refuse(&format!("Slack refused the installation: {why}.")));
    }
    if v["is_enterprise_install"] == true {
        // Not kept, so not left valid either (best effort).
        let _ = app
            .http
            .post(format!("{}/api/auth.revoke", app.base))
            .bearer_auth(v["access_token"].as_str().unwrap_or_default())
            .send()
            .await;
        return Ok(refuse(
            "Organization-wide installs are not supported. Install the app into one workspace.",
        ));
    }
    Ok(Ok(v))
}

/// `DELETE /v1/slack/team`: the instance drops its workspace; the app is
/// uninstalled from it (best effort).
async fn unlink(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
) -> Result<StatusCode, Error> {
    let app = app(&relay)?;
    let gone: Option<(String, Vec<u8>)> = sqlx::query_as(
        "DELETE FROM slack_teams WHERE instance_id = $1::uuid RETURNING team_id, bot_token",
    )
    .bind(&i.id)
    .fetch_optional(&relay.db)
    .await?;
    let Some((team, sealed)) = gone else {
        return Err(Error::NotFound("no Slack workspace linked to this install"));
    };
    tracing::info!(instance_id = %i.id, "slack workspace unlinked by its install");
    uninstall(app, &i.id, &team, &sealed).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `apps.uninstall` with the team's own token (best effort): an unlinked
/// workspace keeps no app that answers nobody.
async fn uninstall(app: &App, instance: &str, team: &str, sealed: &[u8]) {
    let done = match app.open(team, sealed) {
        Ok(token) => app
            .http
            .post(format!("{}/api/apps.uninstall", app.base))
            .form(&[
                ("client_id", app.client_id.as_str()),
                ("client_secret", &app.client_secret),
                ("token", &token),
            ])
            .send()
            .await
            .is_ok_and(|r| r.status().is_success()),
        Err(_) => false,
    };
    if !done {
        tracing::warn!(instance_id = %instance, "slack app not uninstalled from the unlinked workspace");
    }
}

// ── inbound: Events API and slash commands ──────────────────────────────

async fn owner(relay: &Relay, team: &str) -> Result<Option<String>, Error> {
    Ok(
        sqlx::query_scalar("SELECT instance_id::text FROM slack_teams WHERE team_id = $1")
            .bind(team)
            .fetch_optional(&relay.db)
            .await?,
    )
}

/// Queues a Socket Mode style envelope; `Ok(false)` when nobody gets it.
async fn forward(relay: &Relay, team: &str, envelope: &Value) -> Result<bool, Error> {
    let Some(instance) = owner(relay, team).await? else {
        tracing::debug!("slack event for a workspace that is not linked");
        return Ok(false);
    };
    match crate::enqueue_json(&relay.db, &instance, "slack", envelope).await {
        Ok(_) => Ok(true),
        Err(Error::Internal(e)) => Err(Error::Internal(e)),
        // Queue full or install disabled: dropped (Slack would retry in vain).
        Err(e) => {
            tracing::warn!(instance_id = %instance, error = %e, "slack event dropped");
            Ok(true)
        }
    }
}

/// `POST /slack/events`: Slack's Events API.
async fn events(State(relay): State<Relay>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(app) = relay.slack.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !app.signed(&headers, &body) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let team = v["team_id"].as_str().unwrap_or_default();
    let result = match (
        v["type"].as_str(),
        v.pointer("/event/type").and_then(Value::as_str),
    ) {
        (Some("url_verification"), _) => {
            return Json(json!({"challenge": v["challenge"]})).into_response();
        }
        (Some("event_callback"), Some("app_uninstalled")) => {
            drop_team(&relay, team, v["event_time"].as_i64()).await
        }
        (Some("event_callback"), Some("tokens_revoked"))
            if v.pointer("/event/tokens/bot")
                .and_then(Value::as_array)
                .is_some_and(|b| !b.is_empty()) =>
        {
            drop_team(&relay, team, v["event_time"].as_i64()).await
        }
        (Some("event_callback"), Some(kind)) if EVENTS.contains(&kind) => {
            if let Some(id) = v["event_id"].as_str() {
                queue_once(&relay, team, id, &v).await
            } else {
                tracing::warn!("slack event without event_id ignored");
                Ok(())
            }
        }
        _ => Ok(()),
    };
    match result {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => e.into_response(),
    }
}

/// Queues an event unless its id was queued already (Slack retries an
/// event it thinks timed out).
async fn queue_once(relay: &Relay, team: &str, id: &str, v: &Value) -> Result<(), Error> {
    let new = sqlx::query("INSERT INTO slack_seen (event_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(id)
        .execute(&relay.db)
        .await?
        .rows_affected()
        > 0;
    if !new {
        return Ok(());
    }
    let envelope = json!({"type": "events_api", "envelope_id": id, "payload": v});
    if let Err(e) = forward(relay, team, &envelope).await {
        // Not queued: Slack's retry must get through.
        let _ = sqlx::query("DELETE FROM slack_seen WHERE event_id = $1")
            .bind(id)
            .execute(&relay.db)
            .await;
        return Err(e);
    }
    Ok(())
}

/// The app was uninstalled or its bot token revoked: the team's route and
/// token go, unless the team was linked again after the event happened (a
/// late retry must not unlink a fresh install).
async fn drop_team(relay: &Relay, team: &str, at: Option<i64>) -> Result<(), Error> {
    let gone: Option<String> = sqlx::query_scalar(
        "DELETE FROM slack_teams WHERE team_id = $1
           AND ($2::bigint IS NULL OR created_at < to_timestamp($2 + 1))
         RETURNING instance_id::text",
    )
    .bind(team)
    .bind(at)
    .fetch_optional(&relay.db)
    .await?;
    if let Some(instance) = gone {
        tracing::info!(instance_id = %instance, "slack app removed from its workspace; unlinked");
    }
    Ok(())
}

/// `POST /slack/commands`: slash commands (`/link`, `/steer`), queued as
/// Socket Mode `slash_commands` envelopes. The adapter answers through the
/// command's `response_url`.
async fn commands(State(relay): State<Relay>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(app) = relay.slack.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !app.signed(&headers, &body) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(pairs) = serde_urlencoded::from_bytes::<Vec<(String, String)>>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let payload: Map<String, Value> = pairs
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    let team = payload
        .get("team_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let Some(id) = payload.get("trigger_id").and_then(Value::as_str) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let envelope = json!({"type": "slash_commands", "envelope_id": id, "payload": payload});
    match forward(&relay, &team, &envelope).await {
        Ok(true) => StatusCode::OK.into_response(),
        // Shown to the user who typed the command, only to them.
        Ok(false) => "This Slack workspace is not linked to an Octipus install.".into_response(),
        Err(e) => e.into_response(),
    }
}

// ── outbound: the Web API pass-through ──────────────────────────────────

/// Slack's own error shape (`200 {"ok": false}`), which the adapter reads.
fn slack_err(error: &str) -> Response {
    Json(json!({"ok": false, "error": error})).into_response()
}

/// The caller's team and its bot token.
async fn team_of(
    relay: &Relay,
    app: &App,
    i: &Instance,
) -> Result<Option<(String, String)>, Error> {
    let row: Option<(String, Vec<u8>)> =
        sqlx::query_as("SELECT team_id, bot_token FROM slack_teams WHERE instance_id = $1::uuid")
            .bind(&i.id)
            .fetch_optional(&relay.db)
            .await?;
    let Some((team, sealed)) = row else {
        return Ok(None);
    };
    let token = app.open(&team, &sealed)?;
    Ok(Some((team, token)))
}

/// A `team_id` parameter the body names, JSON or form.
fn named_team(ct: &str, body: &[u8]) -> Option<String> {
    if ct.starts_with("application/json") {
        serde_json::from_slice::<Value>(body)
            .ok()?
            .get("team_id")?
            .as_str()
            .map(str::to_owned)
    } else {
        serde_urlencoded::from_bytes::<Vec<(String, String)>>(body)
            .ok()?
            .into_iter()
            .find_map(|(k, v)| (k == "team_id").then_some(v))
    }
}

/// `POST /slack/api/<method>`: one of [`METHODS`], sent on with the bot token
/// of the caller's own workspace.
async fn api(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
    Path(method): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Error> {
    let app = app(&relay)?;
    if !METHODS.contains(&method.as_str()) {
        return Ok(slack_err("unknown_method"));
    }
    let Some((team, token)) = team_of(&relay, app, &i).await? else {
        return Ok(slack_err("not_authed"));
    };
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/x-www-form-urlencoded");
    if named_team(ct, &body).is_some_and(|t| t != team) {
        return Ok(slack_err("team_not_linked_to_this_install"));
    }
    let res = app
        .http
        .post(format!("{}/api/{method}", app.base))
        .header(header::CONTENT_TYPE, ct)
        .bearer_auth(token)
        .body(body)
        .send()
        .await;
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(method, error = %e.without_url(), "slack call failed");
            return Ok(
                (StatusCode::BAD_GATEWAY, slack_err("relay_upstream_failed")).into_response(),
            );
        }
    };
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let retry = res.headers().get(header::RETRY_AFTER).cloned();
    let bytes = res
        .bytes()
        .await
        .map_err(|e| Error::Internal(e.without_url().to_string()))?;
    let mut r = (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response();
    if let Some(v) = retry {
        r.headers_mut().insert(header::RETRY_AFTER, v);
    }
    Ok(r)
}

#[derive(Deserialize)]
struct FileQuery {
    url: String,
}

/// `GET /slack/file?url=<url_private>`: a file shared in the caller's
/// workspace, fetched with its bot token. Only Slack's file host.
async fn file(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
    Query(q): Query<FileQuery>,
) -> Result<Response, Error> {
    let app = app(&relay)?;
    let url = reqwest::Url::parse(&q.url).map_err(|_| Error::BadRequest("url: not a URL"))?;
    if url.origin() != app.files.origin() {
        return Err(Error::Forbidden("url: not a Slack file"));
    }
    let Some((_, token)) = team_of(&relay, app, &i).await? else {
        return Err(Error::Forbidden(
            "no Slack workspace linked to this install",
        ));
    };
    let mut res = app
        .http
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| Error::Internal(format!("Slack file: {}", e.without_url())))?;
    let ct = res.headers().get(header::CONTENT_TYPE).cloned();
    // Slack answers a file it will not give with a redirect or an HTML
    // sign-in page (e.g. without files:read): never passed on as the file.
    let html = ct
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().starts_with("text/html"));
    if !res.status().is_success() || html {
        tracing::warn!(instance_id = %i.id, status = res.status().as_u16(), "slack file not served");
        return Ok((
            StatusCode::BAD_GATEWAY,
            Json(json!({"error": "Slack did not hand out the file"})),
        )
            .into_response());
    }
    let too_large = || {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": "file too large"})),
        )
            .into_response()
    };
    if res
        .content_length()
        .is_some_and(|n| usize::try_from(n).map_or(true, |n| n > MAX_FILE))
    {
        return Ok(too_large());
    }
    let mut out = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|e| Error::Internal(format!("Slack file: {}", e.without_url())))?
    {
        if out.len() + chunk.len() > MAX_FILE {
            return Ok(too_large());
        }
        out.extend_from_slice(&chunk);
    }
    let mut r = out.into_response();
    if let Some(ct) = ct {
        r.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    #[test]
    fn tokens_seal_per_team_and_signatures_check() {
        let app = App::new(
            "id".into(),
            "secret".into(),
            "8f742231b10e8888abcd99yyyzzz85a5",
            &[7u8; 32],
            "https://slack.com",
            "https://files.slack.com",
        )
        .unwrap();
        let sealed = app.seal("T1", "xoxb-1").unwrap();
        assert!(!sealed.windows(6).any(|w| w == b"xoxb-1"));
        assert_eq!(app.open("T1", &sealed).unwrap(), "xoxb-1");
        assert!(app.open("T2", &sealed).is_err(), "bound to its team");
        assert!(App::new("i".into(), "s".into(), "x", &[0; 16], "", "https://x").is_err());

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let sign = |ts: u64, body: &str| {
            let tag = ring::hmac::sign(&app.signing, format!("v0:{ts}:{body}").as_bytes());
            let hex = tag.as_ref().iter().fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            });
            let mut h = HeaderMap::new();
            h.insert("x-slack-request-timestamp", ts.to_string().parse().unwrap());
            h.insert("x-slack-signature", format!("v0={hex}").parse().unwrap());
            h
        };
        assert!(app.signed(&sign(now, "a=1"), b"a=1"));
        assert!(!app.signed(&sign(now, "a=1"), b"a=2"));
        assert!(!app.signed(&sign(now - 301, "a=1"), b"a=1"));
        assert!(!app.signed(&HeaderMap::new(), b""));
        assert_eq!(unhex("0aFf"), Some(vec![10, 255]));
        assert_eq!(unhex("+f"), None);
        assert_eq!(unhex("abc"), None);
    }
}
