//! `/api/email/*` (contract tag `email`, 41 operations), ported from
//! src/api/routes/email*.ts and src/core/email/ (67921d0e, D14).
//!
//! Every provider call runs on the calling user's own Google or Microsoft
//! 365 token (the account a request names with `account`, else the
//! default), and no sender, subject or body is logged. IMAP / POP3 mail is
//! read through the caller's content scope.

mod handlers;
#[cfg(test)]
pub(crate) use handlers::imap_summarize as test_imap_summarize;
mod imap;
mod index;
mod mailbox;
mod normalize;
mod sanitize;
mod send;
mod snooze;
mod triage;

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use axum::routing::{MethodRouter, delete, get, post, put};
use octipus_models::js;
use octipus_models::workspace::ResolveError;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::oauth::OAuthManager;
use crate::pipeline::{Failure, Native, Reply};
use crate::{AppState, NativeRoute};

// The scheduler wires these (registration is the parent's).
pub(crate) use index::{forget as forget_mail_index, sync_due_mail_indexes};
pub(crate) use snooze::wake_due_snoozes;
#[allow(unused_imports)] // Mounted by the coordinator's module sweep.
pub(crate) use triage::automatic::sweep as auto_triage_tick;

type Obj = Map<String, Value>;

/// The routes of the `email` group, for the parent to mount.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    use handlers as h;
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("email"),
    };
    vec![
        (r("GET", "/api/email/accounts"), get(h::accounts)),
        (r("GET", "/api/email/categories"), get(h::categories)),
        (r("PUT", "/api/email/categories"), put(h::put_categories)),
        (
            r("POST", "/api/email/imap/message/{id}/draft"),
            post(h::imap_draft),
        ),
        (
            r("POST", "/api/email/imap/message/{id}/reply-options"),
            post(h::imap_reply_options),
        ),
        (
            r("POST", "/api/email/imap/message/{id}/summarize"),
            post(h::imap_summarize),
        ),
        (
            r("POST", "/api/email/imap/message/{id}/task"),
            post(h::imap_task),
        ),
        (
            r("PUT", "/api/email/imap/triage/label/{id}"),
            put(h::imap_label),
        ),
        (r("GET", "/api/email/inbox"), get(h::inbox)),
        (r("GET", "/api/email/index"), get(h::index_status)),
        (r("PUT", "/api/email/index"), put(h::put_index)),
        (r("GET", "/api/email/message/{id}"), get(h::message)),
        (
            r("POST", "/api/email/message/{id}/archive"),
            post(h::archive),
        ),
        (
            r("GET", "/api/email/message/{id}/attachment/{attachmentId}"),
            get(h::attachment),
        ),
        (r("POST", "/api/email/message/{id}/draft"), post(h::draft)),
        (
            r("POST", "/api/email/message/{id}/mark-read"),
            post(h::mark_read),
        ),
        (
            r("POST", "/api/email/message/{id}/reply-options"),
            post(h::reply_options),
        ),
        (
            r("POST", "/api/email/message/{id}/save-draft"),
            post(h::save_draft),
        ),
        (
            r("POST", "/api/email/message/{id}/summarize"),
            post(h::summarize),
        ),
        (r("POST", "/api/email/message/{id}/task"), post(h::task)),
        (
            r("POST", "/api/email/message/{id}/unarchive"),
            post(h::unarchive),
        ),
        (r("GET", "/api/email/messages"), get(h::messages)),
        (r("POST", "/api/email/messages/batch"), post(h::batch)),
        (r("POST", "/api/email/send"), post(h::send)),
        (r("POST", "/api/email/snooze"), post(h::snooze)),
        (r("GET", "/api/email/snoozed"), get(h::snoozed)),
        (
            r("POST", "/api/email/snoozed/{id}/dismiss"),
            post(h::dismiss),
        ),
        (
            r("POST", "/api/email/snoozed/{id}/unsnooze"),
            post(h::unsnooze),
        ),
        (r("GET", "/api/email/thread/{threadId}"), get(h::thread)),
        (r("POST", "/api/email/triage"), post(h::triage)),
        (r("POST", "/api/email/triage/backlog"), post(h::backlog)),
        (r("PUT", "/api/email/triage/label/{id}"), put(h::label)),
        (r("POST", "/api/email/triage/preview"), post(h::preview)),
        (r("GET", "/api/email/triage/review"), get(h::review)),
        (r("GET", "/api/email/triage/run"), get(h::run_get)),
        (r("POST", "/api/email/triage/run"), post(h::run_start)),
        (
            r("POST", "/api/email/triage/run/cancel"),
            post(h::run_cancel),
        ),
        (r("GET", "/api/email/triage/settings"), get(h::settings)),
        (r("PUT", "/api/email/triage/settings"), put(h::put_settings)),
        (r("POST", "/api/email/uploads"), post(h::upload)),
        (
            r("DELETE", "/api/email/uploads/{id}"),
            delete(h::drop_upload),
        ),
    ]
}

// ── provider roots ───────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) static TEST_ROOT: Mutex<Option<String>> = Mutex::new(None);

/// `(gmail, graph)` hosts: `https://gmail.googleapis.com`, `https://graph.microsoft.com`.
fn roots() -> (String, String) {
    #[cfg(test)]
    if let Some(r) = lock(&TEST_ROOT).clone() {
        return (r.clone(), r);
    }
    (
        "https://gmail.googleapis.com".into(),
        "https://graph.microsoft.com".into(),
    )
}

fn gmail_base() -> String {
    format!("{}/gmail/v1/users/me", roots().0)
}

fn graph_base() -> String {
    format!("{}/v1.0", roots().1)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn enc(s: &str) -> String {
    js::encode_uri_component(s)
}

/// `str.slice(0, n)` in UTF-16 units.
fn cut(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n)]
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `Date.prototype.toISOString`.
fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// `Date.parse(s)` as epoch ms.
fn parse_ms(s: &str) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation)]
    js::date::parse(s)
        .filter(|v| v.is_finite())
        .map(|v| v as i64)
}

// ── errors ───────────────────────────────────────────────────────────────

/// What Node's mail code throws: `MailboxError` (with its status),
/// `EmailInputError`/`SnoozeInputError`, a busy run, a cancelled one, or
/// anything else.
#[derive(Debug)]
pub(crate) enum MErr {
    Mailbox(StatusCode, String),
    Input(String),
    Busy(String),
    Cancelled,
    Other(String),
}

impl MErr {
    fn msg(&self) -> &str {
        match self {
            Self::Mailbox(_, m) | Self::Input(m) | Self::Busy(m) | Self::Other(m) => m,
            Self::Cancelled => "Triage was cancelled.",
        }
    }

    fn other(m: impl Into<String>) -> Self {
        Self::Other(m.into())
    }

    fn mailbox(m: impl Into<String>) -> Self {
        Self::Mailbox(StatusCode::BAD_REQUEST, m.into())
    }
}

impl From<Failure> for MErr {
    fn from(f: Failure) -> Self {
        Self::Other(f.to_string())
    }
}

impl From<ResolveError> for MErr {
    fn from(e: ResolveError) -> Self {
        Self::Other(e.to_string())
    }
}

impl From<sqlx::Error> for MErr {
    fn from(e: sqlx::Error) -> Self {
        tracing::warn!(%e, "email: query failed");
        Self::Other(e.to_string())
    }
}

fn err(status: StatusCode, m: &str) -> Reply {
    Reply::status(status, json!({ "error": m }))
}

fn unauthenticated() -> Reply {
    err(StatusCode::UNAUTHORIZED, "Not authenticated")
}

/// routes/email.ts: every failure is a 400 (a busy run 409).
fn as400(e: &MErr) -> Reply {
    match e {
        MErr::Busy(m) => err(StatusCode::CONFLICT, m),
        _ => err(StatusCode::BAD_REQUEST, e.msg()),
    }
}

/// routes/email-mailbox.ts `failure`: a `MailboxError`'s status, else 400.
fn as_mailbox(e: &MErr) -> Reply {
    match e {
        MErr::Mailbox(s, m) => err(*s, m),
        _ => err(StatusCode::BAD_REQUEST, e.msg()),
    }
}

/// routes/email-compose.ts `failure`: a `MailboxError`'s status, an input error 400, else 502.
fn as_compose(e: &MErr) -> Reply {
    match e {
        MErr::Mailbox(s, m) => err(*s, m),
        MErr::Input(m) => err(StatusCode::BAD_REQUEST, m),
        _ => err(StatusCode::BAD_GATEWAY, e.msg()),
    }
}

// ── schema checks (Elysia's 422) ─────────────────────────────────────────

fn invalid() -> Failure {
    Failure::Validation("request".into())
}

fn body_obj(bytes: &[u8]) -> Result<Obj, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(invalid()),
    }
}

/// A `t.Optional(t.Object(...))` body: absent is an empty object.
fn opt_body(bytes: &[u8]) -> Result<Obj, Failure> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Obj::new());
    }
    body_obj(bytes)
}

/// The body as the account wrapper reads it (any JSON object, else none).
fn loose_body(bytes: &[u8]) -> Obj {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(m)) => m,
        _ => Obj::new(),
    }
}

fn opt_str<'a>(b: &'a Obj, k: &str, min: usize, max: usize) -> Result<Option<&'a str>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::String(s)) if (min..=max).contains(&js::utf16_len(s)) => Ok(Some(s)),
        _ => Err(invalid()),
    }
}

fn req_str<'a>(b: &'a Obj, k: &str, min: usize, max: usize) -> Result<&'a str, Failure> {
    opt_str(b, k, min, max)?.ok_or_else(invalid)
}

fn opt_bool(b: &Obj, k: &str) -> Result<Option<bool>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        _ => Err(invalid()),
    }
}

fn opt_literal<'a>(b: &'a Obj, k: &str, allowed: &[&str]) -> Result<Option<&'a str>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(Some(s)),
        _ => Err(invalid()),
    }
}

/// `t.Integer({ minimum, maximum })`.
fn opt_int(b: &Obj, k: &str, min: i64, max: i64) -> Result<Option<i64>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::Number(n)) => {
            let f = n.as_f64().ok_or_else(invalid)?;
            #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
            if f.fract() == 0.0 && f >= min as f64 && f <= max as f64 {
                Ok(Some(f as i64))
            } else {
                Err(invalid())
            }
        }
        _ => Err(invalid()),
    }
}

/// `t.Object({ email: t.String({ maxLength: 320 }), name: t.Optional(...) })`.
fn address_schema(v: Option<&Value>) -> Result<Value, Failure> {
    let Some(Value::Object(a)) = v else {
        return Err(invalid());
    };
    req_str(a, "email", 0, 320)?;
    opt_str(a, "name", 0, 320)?;
    Ok(Value::Object(a.clone()))
}

/// The query keys a route's schema names; a repeated one is 422 (an array).
fn query(raw: Option<&str>, keys: &[(&str, usize)]) -> Result<HashMap<String, String>, Failure> {
    let mut out = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        let Some((_, max)) = keys.iter().find(|(key, _)| *key == k) else {
            continue;
        };
        if js::utf16_len(&v) > *max || out.insert(k.into_owned(), v.into_owned()).is_some() {
            return Err(invalid());
        }
    }
    Ok(out)
}

/// `new URL(request.url).searchParams.get(key)`.
fn param(raw: Option<&str>, key: &str) -> Option<String> {
    url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

// ── the per-request mail client ──────────────────────────────────────────

/// A further (not default) account of a provider, chosen by the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sel {
    pub(crate) provider: String,
    pub(crate) account: String,
}

/// The calling user's mail access: their tokens, the account chosen.
#[derive(Clone)]
pub(crate) struct Mail {
    state: Arc<AppState>,
    db: PgPool,
    user: String,
    oauth: Arc<OAuthManager>,
    http: reqwest::Client,
    sel: Option<Sel>,
    /// The highest protection level of the mail read through this value and
    /// its clones: what its model calls carry. 0: none has a level.
    level: Arc<AtomicI64>,
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

const PROVIDERS: [&str; 2] = ["google", "microsoft"];

fn provider_label(p: &str) -> &'static str {
    if p == "google" {
        "Google"
    } else {
        "Microsoft 365"
    }
}

fn static_provider(p: &str) -> Option<&'static str> {
    PROVIDERS.into_iter().find(|x| *x == p)
}

impl Mail {
    async fn of(state: &Arc<AppState>, user: &str) -> Result<Self, Failure> {
        let n = native(state)?;
        Ok(Self {
            state: Arc::clone(state),
            db: n.db.clone(),
            user: user.to_owned(),
            oauth: Arc::new(OAuthManager::new(n.db.clone(), n.vault_keys().await?)),
            http: reqwest::Client::new(),
            sel: None,
            level: Arc::default(),
        })
    }

    /// Mail at `level` (`None`: not classified) is read for a model.
    fn carries(&self, level: Option<i64>) {
        self.level
            .fetch_max(imap::effective(level), Ordering::Relaxed);
    }

    /// The level of the mail read so far.
    fn carried_level(&self) -> i64 {
        self.level.load(Ordering::Relaxed)
    }

    fn with_sel(&self, sel: Option<Sel>) -> Self {
        let mut m = self.clone();
        m.sel = sel;
        m
    }

    /// `selectedAccount(provider)`.
    fn selected(&self, provider: &str) -> Option<&str> {
        self.sel
            .as_ref()
            .filter(|s| s.provider == provider)
            .map(|s| s.account.as_str())
    }

    /// `mailboxKey(provider)`.
    fn key(&self, provider: &str) -> String {
        match self.selected(provider) {
            Some(a) if PROVIDERS.contains(&provider) => format!("{provider}:{a}"),
            _ => provider.to_owned(),
        }
    }

    /// `accountOfRequest(provider)`.
    fn account_of_request(&self, provider: &str) -> Obj {
        let mut o = Obj::new();
        if let Some(a) = self.selected(provider) {
            o.insert("account".into(), a.into());
        }
        o
    }

    async fn token_for(
        &self,
        provider: &str,
        account: Option<&str>,
    ) -> Result<Option<String>, MErr> {
        Ok(self
            .oauth
            .valid_token_for(&self.user, provider, account)
            .await?)
    }

    /// `requireToken`.
    async fn token(&self, provider: &str) -> Result<String, MErr> {
        let account = self.selected(provider);
        match self.token_for(provider, account).await? {
            Some(t) => Ok(t),
            None => Err(MErr::other(match account {
                Some(a) => {
                    format!("{a} is not connected. Connect it again in Settings > Integrations.")
                }
                None => format!(
                    "{} is not connected. Connect your account in Settings > Integrations.",
                    provider_label(provider)
                ),
            })),
        }
    }

    /// `detectProvider`: Google first.
    async fn detect_provider(&self) -> Result<Option<&'static str>, MErr> {
        for p in PROVIDERS {
            if self.token_for(p, None).await?.is_some() {
                return Ok(Some(p));
            }
        }
        Ok(None)
    }

    /// `connectedProviders`.
    async fn connected(&self) -> Vec<&'static str> {
        let mut out = vec![];
        for p in PROVIDERS {
            if matches!(self.token_for(p, None).await, Ok(Some(_))) {
                out.push(p);
            }
        }
        out
    }

    /// `resolveProvider(userId, requested)`.
    async fn resolve_provider(
        &self,
        requested: Option<&str>,
    ) -> Result<Option<&'static str>, MErr> {
        let Some(req) = requested.filter(|r| !r.is_empty()) else {
            return self.detect_provider().await;
        };
        let Some(p) = static_provider(req) else {
            return Err(MErr::mailbox(
                "provider must be \"google\" or \"microsoft\".",
            ));
        };
        if !self.connected().await.contains(&p) {
            return Err(MErr::mailbox(format!(
                "{} is not connected. Connect it in Settings → Integrations.",
                provider_label(p)
            )));
        }
        Ok(Some(p))
    }

    /// `call`: JSON over the provider's REST API with a 15 s timeout.
    async fn call(
        &self,
        provider: &str,
        method: &str,
        path: &str,
        body: Option<&Value>,
        prefer: Option<&str>,
    ) -> Result<Value, MErr> {
        let token = self.token(provider).await?;
        let base = if provider == "google" {
            gmail_base()
        } else {
            graph_base()
        };
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|e| MErr::other(e.to_string()))?;
        let mut req = self
            .http
            .request(method, format!("{base}{path}"))
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(15));
        if let Some(p) = prefer {
            req = req.header("Prefer", p);
        }
        if let Some(b) = body {
            req = req.body(b.to_string());
        }
        let res = req.send().await.map_err(|e| MErr::other(e.to_string()))?;
        let status = res.status().as_u16();
        if !res.status().is_success() {
            let detail = res.text().await.unwrap_or_default();
            tracing::warn!(status, detail = cut(&detail, 300), "email: mail API error");
            return Err(MErr::other(format!(
                "Mail provider returned an error (HTTP {status})."
            )));
        }
        if status == 204 {
            return Ok(json!({ "success": true }));
        }
        let text = res.text().await.map_err(|e| MErr::other(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| MErr::other(e.to_string()))
    }

    async fn gmail(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, MErr> {
        self.call("google", method, path, body, None).await
    }

    async fn graph(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, MErr> {
        self.call("microsoft", method, path, body, None).await
    }
}

/// `resolveSelection`: the account a request's `provider` and `account`
/// stand for; `Ok(None)` the default (or none named); `Err` the 400 text.
async fn resolve_selection(
    db: &PgPool,
    user: &str,
    provider: Option<&Value>,
    account: Option<&Value>,
) -> Result<Result<Option<Sel>, String>, Failure> {
    match account {
        None | Some(Value::Null) => return Ok(Ok(None)),
        Some(Value::String(s)) if s.is_empty() => return Ok(Ok(None)),
        _ => {}
    }
    let Some(address) = crate::routes::oauth_rest::normalize_account(account) else {
        return Ok(Err("account must be an email address.".into()));
    };
    let Some(p) = provider.and_then(Value::as_str).and_then(static_provider) else {
        return Ok(Err(
            "An account is named together with its provider (\"google\" or \"microsoft\").".into(),
        ));
    };
    Ok(
        match crate::routes::oauth_rest::account_role(db, user, p, &address).await? {
            None => Err(format!(
                "{address} is not one of your connected {} accounts.",
                provider_label(p)
            )),
            Some(true) => Ok(None),
            Some(false) => Ok(Some(Sel {
                provider: p.into(),
                account: address,
            })),
        },
    )
}

/// `withMailboxAccount` + the route's own sign-in check: the user's mail
/// client in the account the request chose, or the reply (401, 400).
async fn enter(
    state: &Arc<AppState>,
    p: &crate::pipeline::Principal,
    raw: Option<&str>,
    body: &Obj,
) -> Result<Result<Mail, Reply>, Failure> {
    let Some(u) = p.user.as_ref() else {
        return Ok(Err(unauthenticated()));
    };
    let q_account = param(raw, "account").map(Value::from);
    let account = q_account.as_ref().or_else(|| body.get("account"));
    let q_provider = param(raw, "provider").map(Value::from);
    let provider = q_provider.as_ref().or_else(|| body.get("provider"));
    let db = &native(state)?.db;
    let sel = match resolve_selection(db, &u.id, provider, account).await? {
        Ok(s) => s,
        Err(m) => return Ok(Err(err(StatusCode::BAD_REQUEST, &m))),
    };
    Ok(Ok(Mail::of(state, &u.id).await?.with_sel(sel)))
}

/// `mapLimit(items, n, f)`: results in input order.
async fn map_limit<T, R, F, Fut>(items: Vec<T>, n: usize, f: F) -> Vec<R>
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = R>,
{
    use futures_util::StreamExt as _;
    futures_util::stream::iter(items.into_iter().map(f))
        .buffered(n)
        .collect()
        .await
}

/// `users.preferences` (an object, else empty).
async fn preferences(db: &PgPool, user: &str) -> Result<Option<Obj>, sqlx::Error> {
    let row: Option<Option<String>> =
        sqlx::query_scalar("SELECT preferences::text FROM users WHERE id::text = $1")
            .bind(user)
            .fetch_optional(db)
            .await?;
    Ok(
        row.map(|t| match t.and_then(|t| serde_json::from_str(&t).ok()) {
            Some(Value::Object(m)) => m,
            _ => Obj::new(),
        }),
    )
}

/// `userRepository.update(userId, { preferences })`.
async fn save_preferences(db: &PgPool, user: &str, prefs: Obj) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE users SET preferences = $2::jsonb, updated_at = now() WHERE id::text = $1")
        .bind(user)
        .bind(Value::Object(prefs).to_string())
        .execute(db)
        .await?;
    Ok(())
}

/// `markEmailHandled`, best effort (the action already happened).
fn handled(
    db: &PgPool,
    user: &str,
    provider: &str,
    ids: &[String],
    outcome: &str,
    note: &str,
    task: Option<&str>,
) {
    let (db, user, provider, ids, outcome, note, task) = (
        db.clone(),
        user.to_owned(),
        provider.to_owned(),
        ids.to_vec(),
        outcome.to_owned(),
        note.to_owned(),
        task.map(str::to_owned),
    );
    tokio::spawn(async move {
        for id in ids {
            let done = sqlx::query(
                "INSERT INTO email_handled (user_id, provider, message_id, status, outcome, note, task_id, handled_at)
                 VALUES ($1::uuid, $2, $3, 'handled', $4, $5, $6::uuid, now())
                 ON CONFLICT (user_id, provider, message_id) DO UPDATE SET status = 'handled',
                   outcome = excluded.outcome, note = excluded.note, task_id = excluded.task_id,
                   handled_at = excluded.handled_at",
            )
            .bind(&user)
            .bind(&provider)
            .bind(&id)
            .bind(&outcome)
            .bind(&note)
            .bind(task.as_deref())
            .execute(&db)
            .await;
            if let Err(e) = done {
                tracing::warn!(%e, user, "email: could not record a handled message");
            }
        }
    });
}

/// `saveReplyDraft` for the `email-processor` tool: the `SavedDraft` object,
/// or the thrown message.
pub(crate) async fn tool_reply_draft(
    state: &Arc<AppState>,
    user: &str,
    provider: &str,
    id: &str,
    body: &str,
) -> Result<Value, String> {
    let draft =
        async { send::save_reply_draft(&Mail::of(state, user).await?, provider, id, body).await };
    draft.await.map_err(|e: MErr| e.msg().to_owned())
}

/// One connected-inbox operation of the plugin host (`host-mail.ts`'s
/// `InboxDeps`), on the provider `inboxProvider` chose.
pub(crate) enum InboxOp<'a> {
    /// `getInbox`: `{provider, items, nextPageToken?}`.
    List {
        limit: usize,
        page_token: Option<&'a str>,
    },
    /// `getMessage`: the normalized message with its plain `body`.
    Read { id: &'a str },
    /// `saveReplyDraft`.
    ReplyDraft { id: &'a str, body: &'a str },
    /// `saveInboxDraft`: `{draftId}`.
    NewDraft {
        to: &'a [String],
        subject: &'a str,
        body: &'a str,
    },
    /// `sendReply` to one recipient, plain text.
    Send {
        to: &'a str,
        subject: &'a str,
        body: &'a str,
    },
}

/// Runs `op` for `user` in the connected `provider` mailbox: the result, or
/// the thrown message (the plugin host answers it as a failed request).
pub(crate) async fn plugin_inbox(
    state: &Arc<AppState>,
    user: &str,
    provider: &str,
    op: InboxOp<'_>,
) -> Result<Value, String> {
    let run = async {
        let m = Mail::of(state, user).await?;
        match op {
            InboxOp::List { limit, page_token } => mailbox::get_inbox(&m, limit, page_token).await,
            InboxOp::Read { id } => mailbox::read_message(&m, provider, id).await,
            InboxOp::ReplyDraft { id, body } => {
                send::save_reply_draft(&m, provider, id, body).await
            }
            InboxOp::NewDraft { to, subject, body } => {
                send::save_new_draft(&m, provider, to, subject, body).await
            }
            InboxOp::Send { to, subject, body } => {
                let s = send::Send {
                    to: to.to_owned(),
                    cc: None,
                    bcc: None,
                    subject: subject.to_owned(),
                    body: body.to_owned(),
                    html: None,
                    attachments: Vec::new(),
                    reply_to: None,
                };
                send::send_reply(&m, provider, s).await
            }
        }
    };
    run.await.map_err(|e: MErr| e.msg().to_owned())
}

/// All readers of an address, a header or a batch answer, for `crate::hostile`.
#[cfg(test)]
pub(crate) fn hostile_input(text: &str) {
    let _ = normalize::parse_address_list(Some(text));
    let _ = normalize::decode_b64url(text);
    let _ = mailbox::parse_gmail_batch("multipart/mixed; boundary=\"b\"", text);
    let _ = send::parse_recipient_list(Some(text), "to");
    super::channels::email::hostile_input(text);
}

#[cfg(test)]
pub(crate) fn sanitize_mail(html: &str) -> String {
    let _ = normalize::html_to_text(html);
    sanitize::sanitize(html, sanitize::MAIL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_keys_bounds_and_repeats() {
        let q = query(Some("limit=5&x=1"), &[("limit", 3)])
            .ok()
            .unwrap_or_default();
        assert_eq!(q.get("limit").map(String::as_str), Some("5"));
        assert!(query(Some("limit=1&limit=2"), &[("limit", 3)]).is_err());
        assert!(query(Some("limit=1234"), &[("limit", 3)]).is_err());
        assert_eq!(cut("a😀b", 3), "a😀");
    }
}
