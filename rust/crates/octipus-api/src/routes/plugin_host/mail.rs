//! `mail:read`, `mail:draft` and `mail:send` (src/plugins/packages/host-mail.ts
//! over host-sources.ts), and the helpers the mail, calendar, collector and
//! agent families share.
//!
//! Native: the Mail module's mailboxes (`source: mail`) end to end, over
//! [`PgMail`] and its SMTP send; the connected inbox's refusals and its
//! provider detection. Not native: the Gmail / Microsoft 365 inbox reads,
//! drafts and sends themselves (src/core/email/service.ts has no Rust port):
//! they fail as Node's `run` answers a thrown error, owner N1 67921d0e.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use octipus_models::js;
use octipus_tools::ToolContext;
use octipus_tools::environment::SpaceRun;
use octipus_tools::mail::pg::DraftPatch;
use octipus_tools::mail::{
    Mail, MailAccount, MailDraftWrite, MailListFilter, MailMessage, PgMail, SendError, clean_body,
    clean_subject, parse_recipients, reply_draft,
};
use octipus_tools::permissions::{Rules, Scope};
use octipus_tools::session_level::SessionLevels;
use serde_json::{Map, Value, json};

use super::authz::{Authorized, Host, LIMITS, Out, run};
use super::validate as v;
use super::{HostGrant, note_host_read, now_ms, raise_session_level};
use crate::AppState;
use crate::pipeline::{Failure, Native};

pub(super) type Obj = Map<String, Value>;

/// The inbox's messages carry no protection level: unclear.
const INBOX_LEVEL: u8 = 4;
/// The most characters (UTF-16) of a message's text handed back.
const MAIL_TEXT_MAX: usize = 50_000;
/// Messages one package may send for one user in an hour.
const MAIL_SENDS_PER_HOUR: f64 = 20.0;

// ── Shared by the families of this fork ────────────────────────────────────

pub(super) fn invalid() -> Response {
    Failure::Validation("request".into()).into_response()
}

pub(super) fn body_of(bytes: &[u8], check: fn(&Obj) -> bool) -> Option<Obj> {
    match v::body(bytes)? {
        Value::Object(o) if check(&o) => Some(o),
        _ => None,
    }
}

pub(super) fn query_of(raw: Option<&str>, check: fn(&Obj) -> bool) -> Option<Obj> {
    v::query(raw).filter(check)
}

/// A host module's refusal (`{ ok: false, status, code, error }`).
#[derive(Debug)]
pub(super) struct Refusal {
    pub(super) status: StatusCode,
    pub(super) code: &'static str,
    pub(super) error: String,
    pub(super) retry_after: Option<i64>,
}

impl Refusal {
    pub(super) fn new(status: u16, code: &'static str, error: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            code,
            error: error.into(),
            retry_after: None,
        }
    }

    /// `outcomeOf`: the status, `{ error, code }`, the code in the audit details.
    pub(super) fn out(self) -> Out {
        let mut out = Out::refuse(self.status, self.error, self.code);
        out.retry_after = self.retry_after;
        out
    }
}

pub(super) type Outcome<T> = Result<Result<T, Refusal>, Failure>;

/// An outcome as the endpoint's answer, with `details` on success.
pub(super) fn answer(outcome: Result<Value, Refusal>, details: &[(&str, Value)]) -> Out {
    match outcome {
        Ok(body) => details
            .iter()
            .fold(Out::ok(body), |o, (k, v)| o.detail(k, v.clone())),
        Err(r) => r.out(),
    }
}

pub(super) fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("plugin host without a database"))
}

/// `noteRead`: what the call read raises it, its session and the package's level to.
pub(super) async fn note_read(a: &Authorized, level: u8) -> Result<(), Failure> {
    if level <= 1 {
        return Ok(());
    }
    raise_session_level(&a.db, a.grant.session_id.as_deref(), level).await;
    note_host_read(&a.db, &a.grant, level).await
}

/// The live config value of `key` (`getConfig()` as the settings service holds it).
pub(super) async fn config(native: &Native, key: &str) -> Value {
    native
        .settings()
        .current()
        .await
        .and_then(|s| s.service.get(key).cloned())
        .unwrap_or(Value::Null)
}

/// A whole-number config value in `range`, else `default` (the schema's default).
pub(super) async fn config_int(
    native: &Native,
    key: &str,
    default: i64,
    range: std::ops::RangeInclusive<i64>,
) -> i64 {
    config(native, key)
        .await
        .as_f64()
        .filter(|n| n.fract() == 0.0)
        .map(|n| {
            #[allow(clippy::cast_possible_truncation)]
            let n = n as i64;
            n
        })
        .filter(|n| range.contains(n))
        .unwrap_or(default)
}

async fn modules_on(native: &Native) -> std::collections::HashSet<&'static str> {
    let listed = native
        .settings()
        .current()
        .await
        .map(|s| s.modules_enabled.clone())
        .unwrap_or_default();
    crate::routes::tool_registry::modules_on(&listed)
}

/// `isToolOn(tool)`.
pub(super) async fn tool_on(native: &Native, tool: &str) -> bool {
    crate::routes::tool_registry::is_tool_on(tool, &modules_on(native).await)
}

/// `isModuleOn(module)`.
pub(super) async fn module_on(native: &Native, module: &str) -> bool {
    modules_on(native).await.contains(module)
}

/// Whether the user's rules deny `tool.action` (an ASK is no denial), in
/// the workspace `workspace_id` and session `session_id`.
pub(super) async fn denies(
    native: &Native,
    user_id: &str,
    session_id: &str,
    workspace_id: Option<&str>,
    tool: &str,
    action: &str,
) -> Result<bool, Failure> {
    denies_with(
        native,
        user_id,
        session_id,
        workspace_id,
        tool,
        action,
        &Map::new(),
    )
    .await
}

/// `denies` with the call's arguments (`check(user, tool, action, args, …)`).
pub(super) async fn denies_with(
    native: &Native,
    user_id: &str,
    session_id: &str,
    workspace_id: Option<&str>,
    tool: &str,
    action: &str,
    args: &Map<String, Value>,
) -> Result<bool, Failure> {
    let settings = native.settings().current().await;
    let rules = Rules::from_setting(settings.as_ref().map(|s| &s.permission_rules));
    let scope = Scope {
        user_id: user_id.to_owned(),
        session_id: session_id.to_owned(),
        workspace_id: workspace_id.map(str::to_owned),
        email: false,
        account_authority: false,
    };
    let manifest = super::manifest_permission(tool, action);
    let check = octipus_tools::permissions::check(
        &native.db,
        &rules,
        &scope,
        tool,
        action,
        args,
        manifest.as_ref(),
        false,
    )
    .await
    .map_err(Failure::internal)?;
    Ok(check.level == octipus_tools::permissions::Level::Deny)
}

/// `ruleDenies(grant, rule)`.
pub(super) async fn grant_denies(
    native: &Native,
    g: &HostGrant,
    tool: &str,
    action: &str,
) -> Result<bool, Failure> {
    denies(
        native,
        &g.user_id,
        g.session_id.as_deref().unwrap_or_default(),
        g.workspace_id.as_deref(),
        tool,
        action,
    )
    .await
}

pub(super) fn denied(what: &str) -> Refusal {
    Refusal::new(
        403,
        "denied_by_rule",
        format!("Your permission rules do not allow {what}"),
    )
}

/// `personalOnly`.
pub(super) fn personal_only(a: &Authorized, what: &str) -> Option<Refusal> {
    a.principal.is_shared().then(|| {
        Refusal::new(
            403,
            "personal_only",
            format!("{what} belongs to your personal workspace; this call ran in a space"),
        )
    })
}

pub(super) fn inbox_off() -> Refusal {
    Refusal::new(
        404,
        "module_off",
        "The Inbox module (Google, Microsoft 365) is not enabled",
    )
}

/// `effectiveProtectionLevel`.
pub(super) fn effective(level: Option<i64>) -> u8 {
    level
        .filter(|l| (1..=4).contains(l))
        .and_then(|l| u8::try_from(l).ok())
        .unwrap_or(4)
}

/// `aboveMax`.
pub(super) fn above_max(level: u8, max: u8) -> Refusal {
    Refusal::new(
        403,
        "protection_level",
        format!("It is at protection level {level}; this package may see up to {max}"),
    )
}

/// `checkRateLimit(key, { capacity, refillPerSecond })`: `Err(retry_after)`.
pub(super) fn limited(key: &str, capacity: f64, refill: f64) -> Result<(), i64> {
    LIMITS.check(key, capacity, refill, now_ms())
}

/// `scope.can('write')` of a space principal (`SpaceError('forbidden_role')`,
/// answered by `run` as 403 with its code).
pub(super) async fn space_write_refusal(a: &Authorized) -> Result<Option<Refusal>, Failure> {
    if !a.principal.is_shared() {
        return Ok(None);
    }
    let role: Option<String> = sqlx::query_scalar(
        "SELECT role FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(a.principal.workspace_id())
    .bind(&a.principal.user_id)
    .fetch_optional(&a.db)
    .await?;
    Ok(match role.as_deref() {
        Some("owner" | "editor") => None,
        Some(r) => Some(Refusal::new(
            403,
            "forbidden_role",
            format!("Your role ({r}) cannot write in this space"),
        )),
        None => Some(Refusal::new(404, "not_found", "Space not found")),
    })
}

fn not_found(what: &str) -> Refusal {
    Refusal::new(404, "not_found", format!("{what} not found"))
}

fn bad(error: impl Into<String>) -> Refusal {
    Refusal::new(400, "invalid", error)
}

// ── The Mail module, through the call's content scope ─────────────────────

/// The Mail module's repository and send path for one call (`contentRepos(principal).mail`).
struct Repo {
    mail: Mail<PgMail>,
    ctx: ToolContext,
    channel: Option<String>,
}

impl Repo {
    async fn of(native: &Native, a: &Authorized) -> Self {
        let ws = a.principal.workspace_id().to_owned();
        let shared = a.principal.is_shared();
        let ctx = ToolContext {
            user_id: a.principal.user_id.clone(),
            workspace_id: Some(ws.clone()),
            in_space: shared,
            space: shared.then_some(SpaceRun {
                workspace_id: ws,
                github_token: None,
                may_write: false,
                author: None,
                guest_folders: None,
            }),
            ..ToolContext::default()
        };
        let keys = native.vault_keys().await.ok();
        let db = native.db.clone();
        let secret: octipus_tools::mail::pg::SystemSecret = Box::new(move |name| {
            let (db, keys) = (db.clone(), keys.clone());
            Box::pin(async move {
                let keys = keys?;
                crate::routes::vault::get_by_name(&db, &keys, "system", &name)
                    .await
                    .unwrap_or_else(|err| {
                        tracing::warn!(%err, "Failed to retrieve system secret");
                        None
                    })
            })
        });
        let channel = config(native, "emailChannel.accountId")
            .await
            .as_str()
            .map(|s| js::trim(s).to_owned())
            .filter(|s| !s.is_empty());
        let held = channel.clone();
        let pg = PgMail::new(
            native.db.clone(),
            Arc::new(SessionLevels::new(native.db.clone(), false)),
            secret,
            Box::new(move || held.clone()),
        );
        Self {
            mail: Mail::new(pg),
            ctx,
            channel,
        }
    }

    fn pg(&self) -> &PgMail {
        self.mail.host()
    }

    /// `isEmailChannelMailbox(id)`.
    fn is_channel(&self, id: Option<&str>) -> bool {
        self.channel.is_some() && id.is_some_and(|i| !i.is_empty()) && self.channel.as_deref() == id
    }

    async fn accounts(&self) -> Result<Vec<MailAccount>, Failure> {
        use octipus_tools::mail::MailHost as _;
        self.pg()
            .accounts(&self.ctx)
            .await
            .map_err(Failure::internal)
    }

    async fn account(&self, id: &str) -> Result<Option<MailAccount>, Failure> {
        use octipus_tools::mail::MailHost as _;
        self.pg()
            .account(&self.ctx, id)
            .await
            .map_err(Failure::internal)
    }

    async fn message(&self, id: &str) -> Result<Option<MailMessage>, Failure> {
        use octipus_tools::mail::MailHost as _;
        self.pg()
            .message(&self.ctx, id)
            .await
            .map_err(Failure::internal)
    }

    async fn list(&self, f: MailListFilter) -> Result<Vec<MailMessage>, Failure> {
        use octipus_tools::mail::MailHost as _;
        self.pg()
            .list(&self.ctx, f)
            .await
            .map_err(Failure::internal)
    }
}

/// `mailModuleRefusal(grant, action)`.
async fn mail_module_refusal(
    native: &Native,
    g: &HostGrant,
    action: &str,
) -> Result<Option<Refusal>, Failure> {
    if !tool_on(native, "mail").await {
        return Ok(Some(Refusal::new(
            404,
            "module_off",
            "The Mail module is not enabled",
        )));
    }
    Ok(grant_denies(native, g, "mail", action)
        .await?
        .then(|| denied(&format!("mail {action}"))))
}

/// `inboxProvider(grant, principal, action)`: the connected provider, or the refusal.
async fn inbox_provider(native: &Native, a: &Authorized, action: &str) -> Outcome<&'static str> {
    if let Some(r) = personal_only(a, "The connected inbox") {
        return Ok(Err(r));
    }
    if !module_on(native, "inbox").await {
        return Ok(Err(inbox_off()));
    }
    let manager = crate::oauth::OAuthManager::new(native.db.clone(), native.vault_keys().await?);
    let mut provider = None;
    for p in ["google", "microsoft"] {
        if manager
            .valid_token_for(&a.grant.user_id, p, None)
            .await?
            .is_some()
        {
            provider = Some(p);
            break;
        }
    }
    let Some(provider) = provider else {
        return Ok(Err(Refusal::new(
            404,
            "not_connected",
            "No Gmail or Microsoft 365 account is connected",
        )));
    };
    let tool = if provider == "google" {
        "google-workspace"
    } else {
        "microsoft365"
    };
    let rule = if action == "read" {
        "email_read"
    } else {
        "email_send"
    };
    if grant_denies(native, &a.grant, tool, rule).await? {
        return Ok(Err(denied(&format!(
            "mail {action} in your {provider} account"
        ))));
    }
    Ok(Ok(provider))
}

/// `sendRefusal`.
fn send_refusal(g: &HostGrant) -> Option<Refusal> {
    let level = g.read_level();
    (level > g.max_protection).then(|| Refusal::new(
        403,
        "read_level",
        format!("This call works at protection level {level} (what the package has read for this user, or what the calling session holds); a package that sends mail may carry out data up to level {} only", g.max_protection),
    ))
}

/// `claimSend`: one send per approved call, `MAIL_SENDS_PER_HOUR` an hour.
fn claim_send(g: &HostGrant) -> Option<Refusal> {
    use std::sync::atomic::Ordering;
    if g.mail_sent.load(Ordering::Relaxed) {
        return Some(Refusal::new(
            409,
            "one_send_per_call",
            "One approved call sends one message",
        ));
    }
    if limited(
        &format!("plugin-mail-send:{}:{}", g.plugin, g.user_id),
        MAIL_SENDS_PER_HOUR,
        MAIL_SENDS_PER_HOUR / 3600.0,
    )
    .is_err()
    {
        return Some(Refusal::new(
            429,
            "rate_limited",
            format!("A package sends at most {MAIL_SENDS_PER_HOUR} messages an hour for one user"),
        ));
    }
    g.mail_sent.store(true, Ordering::Relaxed);
    None
}

/// `summaryOf`.
fn summary_of(m: &MailMessage) -> Value {
    json!({
        "id": m.id, "source": "mail", "accountId": m.account_id, "status": m.status,
        "from": m.from_address, "to": m.to_addresses, "cc": m.cc_addresses,
        "subject": m.subject, "preview": m.snippet, "date": m.date, "unread": m.unread,
        "attachments": m.attachments.len(), "protectionLevel": effective(m.protection_level),
    })
}

/// `s.slice(0, n)` and whether it cut.
fn cut(s: &str, n: usize) -> (&str, bool) {
    (&s[..js::utf16_to_byte(s, n)], js::utf16_len(s) > n)
}

/// JS truthiness of an optional body member.
fn truthy(b: &Obj, k: &str) -> bool {
    match b.get(k) {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Bool(x)) => *x,
        Some(_) => true,
    }
}

fn text<'a>(b: &'a Obj, k: &str) -> Option<&'a str> {
    b.get(k).and_then(Value::as_str)
}

/// `pluginItemsRepository.record / owns / forget`: what the package created.
#[derive(Clone, Copy)]
pub(super) enum Item {
    Record,
    Owns,
    Forget,
}

pub(super) async fn item(
    db: &sqlx::PgPool,
    verb: Item,
    g: &HostGrant,
    kind: &str,
    provider: &str,
    item_id: &str,
) -> Result<bool, Failure> {
    const KEY: &str =
        "package_name = $1 AND user_id = $2::uuid AND kind = $3 AND provider = $4 AND item_id = $5";
    let sql = match verb {
        Item::Record => "INSERT INTO plugin_items (package_name, user_id, kind, provider, item_id)
             VALUES ($1, $2::uuid, $3, $4, $5) ON CONFLICT DO NOTHING RETURNING true"
            .to_owned(),
        Item::Owns => format!("SELECT EXISTS (SELECT 1 FROM plugin_items WHERE {KEY})"),
        Item::Forget => format!("DELETE FROM plugin_items WHERE {KEY} RETURNING true"),
    };
    let found: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(&g.plugin)
        .bind(&g.user_id)
        .bind(kind)
        .bind(provider)
        .bind(item_id)
        .fetch_optional(db)
        .await?;
    Ok(found.unwrap_or(false))
}

// ── mail:read ─────────────────────────────────────────────────────────────

pub(crate) async fn mail_accounts(h: Host) -> Response {
    let state = Arc::clone(&h.state);
    run(&h, "mail.accounts", Some("mail:read"), false, |a| async move {
        let native = native(&state)?;
        let accounts: Vec<Value> = if mail_module_refusal(native, &a.grant, "read")
            .await?
            .is_some()
        {
            Vec::new()
        } else {
            let repo = Repo::of(native, &a).await;
            repo.accounts()
                .await?
                .iter()
                .filter(|x| !repo.is_channel(Some(&x.id)))
                .map(|x| json!({"id": x.id, "label": x.label, "address": x.address, "canSend": x.outgoing.is_some()}))
                .collect()
        };
        let inbox = match inbox_provider(native, &a, "read").await? {
            Ok(p) => json!({"provider": p, "protectionLevel": INBOX_LEVEL}),
            Err(_) => Value::Null,
        };
        Ok(Out::ok(json!({"accounts": accounts, "inbox": inbox})))
    })
    .await
}

pub(crate) async fn mail_list(h: Host, RawQuery(q): RawQuery) -> Response {
    let Some(q) = query_of(q.as_deref(), v::mail_query) else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(&h, "mail.list", Some("mail:read"), false, |a| async move {
        let native = native(&state)?;
        Ok(answer(list_mail(&state, native, &a, &q).await?, &[]))
    })
    .await
}

async fn list_mail(
    state: &Arc<AppState>,
    native: &Native,
    a: &Authorized,
    q: &Obj,
) -> Outcome<Value> {
    let g = &a.grant;
    // `Number.parseInt(limit, 10) || undefined`, then `max(1, min(100, limit ?? 25))`.
    let limit = text(q, "limit")
        .and_then(crate::routes::notifications::js_parse_int)
        .filter(|n| *n != 0.0)
        .unwrap_or(25.0)
        .clamp(1.0, 100.0);
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit as i64;
    if text(q, "source") == Some("inbox") {
        if let Err(r) = inbox_provider(native, a, "read").await? {
            return Ok(Err(r));
        }
        if INBOX_LEVEL > g.max_protection {
            return Ok(Err(above_max(INBOX_LEVEL, g.max_protection)));
        }
        let unread = text(q, "unread") == Some("true");
        if ["accountId", "status", "q"]
            .iter()
            .any(|k| text(q, k).is_some_and(|s| !s.is_empty()))
            || unread
        {
            return Ok(Err(bad("The inbox lists by page only (limit, cursor)")));
        }
        return list_inbox(state, a, q, limit).await;
    }
    if let Some(r) = mail_module_refusal(native, g, "read").await? {
        return Ok(Err(r));
    }
    let mut before = None;
    if let Some(cursor) = text(q, "cursor").filter(|c| !c.is_empty()) {
        let mut parts = cursor.split('|');
        let (iso, id) = (parts.next().unwrap_or_default(), parts.next());
        let date = chrono::DateTime::parse_from_rfc3339(iso).ok();
        match (date, id.filter(|i| !i.is_empty())) {
            (Some(d), Some(id)) => {
                before = Some((
                    d.to_utc().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                    id.to_owned(),
                ));
            }
            _ => return Ok(Err(bad("cursor is the \"next\" of an earlier list"))),
        }
    }
    let repo = Repo::of(native, a).await;
    if repo.is_channel(text(q, "accountId")) {
        return Ok(Ok(json!({"messages": [], "next": null})));
    }
    let page = repo
        .list(MailListFilter {
            account_id: text(q, "accountId").map(str::to_owned),
            status: Some(text(q, "status").unwrap_or("received").to_owned()),
            unread: text(q, "unread") == Some("true"),
            q: text(q, "q").map(|s| cut(s, 200).0.to_owned()),
            limit,
            max_level: Some(i64::from(g.max_protection)),
            before,
        })
        .await?;
    let rows: Vec<&MailMessage> = page
        .iter()
        .filter(|m| !repo.is_channel(Some(&m.account_id)))
        .collect();
    let level = rows
        .iter()
        .map(|m| effective(m.protection_level))
        .fold(1, u8::max);
    note_read(a, level).await?;
    let next = match page.last() {
        Some(last) if i64::try_from(page.len()).ok() == Some(limit) => {
            json!(format!("{}|{}", last.date, last.id))
        }
        _ => Value::Null,
    };
    let messages: Vec<Value> = rows.into_iter().map(summary_of).collect();
    Ok(Ok(json!({"messages": messages, "next": next})))
}

/// `listMail` on the connected inbox: one provider page, newest first.
async fn list_inbox(state: &Arc<AppState>, a: &Authorized, q: &Obj, limit: i64) -> Outcome<Value> {
    let limit = usize::try_from(limit).unwrap_or(25);
    let page = inbox(
        state,
        a,
        "",
        crate::routes::email::InboxOp::List {
            limit,
            page_token: text(q, "cursor").filter(|c| !c.is_empty()),
        },
    )
    .await?;
    note_read(a, INBOX_LEVEL).await?;
    let messages: Vec<Value> = page
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|m| {
            json!({
                "id": m["id"], "source": "inbox", "provider": page["provider"], "from": m["from"],
                "subject": m["subject"], "preview": m["snippet"], "date": m["receivedAt"],
                "unread": m["unread"], "protectionLevel": INBOX_LEVEL,
            })
        })
        .collect();
    let next = page.get("nextPageToken").cloned().unwrap_or(Value::Null);
    Ok(Ok(json!({"messages": messages, "next": next})))
}

/// One connected-inbox call (`InboxDeps`); a provider failure is thrown,
/// as Node's `run` answers it.
async fn inbox(
    state: &Arc<AppState>,
    a: &Authorized,
    provider: &str,
    op: crate::routes::email::InboxOp<'_>,
) -> Result<Value, Failure> {
    crate::routes::email::plugin_inbox(state, &a.grant.user_id, provider, op)
        .await
        .map_err(Failure::internal)
}

/// A saved inbox draft as the host answers it.
fn inbox_draft(saved: &Value, provider: &str) -> Value {
    json!({
        "id": saved.get("draftId").and_then(Value::as_str).unwrap_or_default(),
        "source": "inbox", "provider": provider, "protectionLevel": INBOX_LEVEL,
    })
}

/// `PROVIDER_ID_RE`: `/^[A-Za-z0-9_=+/-]{1,1024}$/`.
fn provider_id(id: &str) -> bool {
    (1..=1024).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_=+/-".contains(&c))
}

pub(crate) async fn mail_read(h: Host, Path(id): Path<String>, RawQuery(q): RawQuery) -> Response {
    let Some(q) = (v::id(&id, 1, 1024))
        .then(|| query_of(q.as_deref(), v::mail_source_query))
        .flatten()
    else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(&h, "mail.read", Some("mail:read"), false, |a| async move {
        let native = native(&state)?;
        Ok(answer(
            read_mail(&state, native, &a, text(&q, "source"), &id).await?,
            &[],
        ))
    })
    .await
}

async fn read_mail(
    state: &Arc<AppState>,
    native: &Native,
    a: &Authorized,
    source: Option<&str>,
    id: &str,
) -> Outcome<Value> {
    let g = &a.grant;
    if source == Some("inbox") {
        let provider = match inbox_provider(native, a, "read").await? {
            Ok(p) => p,
            Err(r) => return Ok(Err(r)),
        };
        if INBOX_LEVEL > g.max_protection {
            return Ok(Err(above_max(INBOX_LEVEL, g.max_protection)));
        }
        if !provider_id(id) {
            return Ok(Err(not_found("Message")));
        }
        let m = inbox(
            state,
            a,
            provider,
            crate::routes::email::InboxOp::Read { id },
        )
        .await?;
        note_read(a, INBOX_LEVEL).await?;
        let (text, truncated) = cut(m["body"].as_str().unwrap_or_default(), MAIL_TEXT_MAX);
        return Ok(Ok(json!({
            "id": m["id"], "source": "inbox", "provider": provider, "from": m["from"],
            "to": m.get("to").filter(|t| !t.is_null()).cloned().unwrap_or_else(|| json!([])),
            "subject": m["subject"], "date": m["receivedAt"], "unread": m["unread"],
            "text": text, "truncated": truncated, "protectionLevel": INBOX_LEVEL,
        })));
    }
    if let Some(r) = mail_module_refusal(native, g, "read").await? {
        return Ok(Err(r));
    }
    let repo = Repo::of(native, a).await;
    let Some(m) = repo.message(id).await? else {
        return Ok(Err(not_found("Message")));
    };
    let level = effective(m.protection_level);
    // Above maxProtection a message is not there for the package: its level is not said either.
    if level > g.max_protection || repo.is_channel(Some(&m.account_id)) {
        return Ok(Err(not_found("Message")));
    }
    note_read(a, level).await?;
    let (body, truncated) = cut(&m.body_text, MAIL_TEXT_MAX);
    let mut v = summary_of(&m);
    v["text"] = body.into();
    v["truncated"] = truncated.into();
    v["attachments"] = m
        .attachments
        .iter()
        .map(|x| json!({"filename": x.filename, "contentType": x.content_type, "size": x.size}))
        .collect();
    Ok(Ok(v))
}

// ── mail:draft and mail:send ──────────────────────────────────────────────

/// A Mail module draft composed from a request (`composeMailDraft`).
struct Composed {
    account: MailAccount,
    data: MailDraftWrite,
    level: u8,
    reply_to: Option<String>,
}

/// `replyReadRefusal`.
async fn reply_read_refusal(
    native: &Native,
    a: &Authorized,
    source: &str,
) -> Result<Option<Refusal>, Failure> {
    if !a.grant.scopes.iter().any(|s| s == "mail:read") {
        return Ok(Some(Refusal::new(
            403,
            "scope_missing",
            "A reply reads the message it answers: it needs the scope mail:read",
        )));
    }
    if source == "mail" {
        return mail_module_refusal(native, &a.grant, "read").await;
    }
    Ok(inbox_provider(native, a, "read").await?.err())
}

/// `composeMailDraft` + `composeRefusal`: `Err` is the refusal (404 when nothing to answer).
async fn compose(native: &Native, a: &Authorized, repo: &Repo, b: &Obj) -> Outcome<Composed> {
    let g = &a.grant;
    let body = clean_body(b.get("body"));
    if let Some(reply_to) = text(b, "replyTo") {
        if ["accountId", "to", "cc", "subject"]
            .iter()
            .any(|k| truthy(b, k))
        {
            return Ok(Err(bad(
                "A reply takes its account, recipients and subject from replyTo",
            )));
        }
        if let Some(r) = reply_read_refusal(native, a, "mail").await? {
            return Ok(Err(r));
        }
        let Some(original) = repo.message(reply_to).await? else {
            return Ok(Err(not_found("Message")));
        };
        if original.status != "received" || repo.is_channel(Some(&original.account_id)) {
            return Ok(Err(not_found("Message")));
        }
        let level = effective(original.protection_level);
        if level > g.max_protection {
            return Ok(Err(not_found("Message")));
        }
        let Some(account) = repo.account(&original.account_id).await? else {
            return Ok(Err(not_found("Message")));
        };
        note_read(a, level).await?;
        let data = match reply_draft(
            &account,
            &original,
            &body,
            b.get("replyAll") == Some(&Value::Bool(true)),
        ) {
            Ok(d) => d,
            Err(e) => return Ok(Err(bad(e))),
        };
        // `replyProtectionLevel`: no account default leaves it unclear.
        let reply_level = account
            .default_protection_level
            .map(|d| d.max(i64::from(level)));
        return Ok(Ok(Composed {
            level: g.read_level().max(effective(reply_level)),
            account,
            data,
            reply_to: Some(original.id),
        }));
    }
    if b.get("replyAll") == Some(&Value::Bool(true)) {
        return Ok(Err(bad("replyAll goes with replyTo")));
    }
    let account =
        match text(b, "accountId").filter(|id| !id.is_empty() && !repo.is_channel(Some(id))) {
            Some(id) => repo.account(id).await?,
            None => None,
        };
    let Some(account) = account else {
        return Ok(Err(bad(
            "Name the account to send from (accountId, from GET /mail/accounts) or a message to reply to (replyTo)",
        )));
    };
    #[allow(clippy::match_same_arms)] // Node's order: to, empty to, cc
    let (to, cc) = match (parse_recipients(b.get("to")), parse_recipients(b.get("cc"))) {
        (Err(e), _) => return Ok(Err(bad(e))),
        (Ok(to), _) if to.is_empty() => {
            return Ok(Err(bad("A new message needs at least one recipient")));
        }
        (Ok(_), Err(e)) => return Ok(Err(bad(e))),
        (Ok(to), Ok(cc)) => (to, cc),
    };
    Ok(Ok(Composed {
        level: g
            .read_level()
            .max(effective(account.default_protection_level)),
        data: MailDraftWrite {
            to_addresses: to,
            cc_addresses: cc,
            subject: clean_subject(b.get("subject")),
            body_text: body,
            in_reply_to: None,
            references: None,
        },
        account,
        reply_to: None,
    }))
}

/// `sourceOf`.
fn source_of(g: &HostGrant, reply_to: Option<&str>) -> Value {
    let mut s = json!({"plugin": g.plugin, "tool": g.tool});
    if let Some(r) = reply_to {
        s["replyTo"] = r.into();
    }
    s
}

/// Store a composed draft as the package's (`createDraft` + `record`).
async fn store_draft(a: &Authorized, repo: &Repo, c: Composed) -> Result<MailMessage, Failure> {
    let draft = repo
        .pg()
        .insert_draft(
            &repo.ctx,
            &c.account,
            c.data,
            Some(Some(i64::from(c.level))),
            Some(source_of(&a.grant, c.reply_to.as_deref())),
        )
        .await
        .map_err(Failure::internal)?;
    item(
        &a.db,
        Item::Record,
        &a.grant,
        "mail_draft",
        "mail",
        &draft.id,
    )
    .await?;
    Ok(draft)
}

/// Plain inbox recipients (`inboxRecipients`).
fn inbox_recipients(v: Option<&Value>) -> Result<Vec<String>, Refusal> {
    parse_recipients(v)
        .map(|r| r.into_iter().map(|a| a.address).collect())
        .map_err(bad)
}

pub(crate) async fn mail_draft(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::mail_compose) else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(
        &h,
        "mail.draft",
        Some("mail:draft"),
        false,
        |a| async move {
            let native = native(&state)?;
            let out = create_draft(&state, native, &a, &b).await?;
            let id = out.as_ref().ok().map(|v| v["id"].clone());
            Ok(answer(
                out,
                &id.map(|i| ("draftId", i)).into_iter().collect::<Vec<_>>(),
            ))
        },
    )
    .await
}

async fn create_draft(
    state: &Arc<AppState>,
    native: &Native,
    a: &Authorized,
    b: &Obj,
) -> Outcome<Value> {
    let g = &a.grant;
    if text(b, "source") == Some("inbox") {
        let provider = match inbox_provider(native, a, "draft").await? {
            Ok(p) => p,
            Err(r) => return Ok(Err(r)),
        };
        let body = clean_body(b.get("body"));
        if js::trim(&body).is_empty() {
            return Ok(Err(bad("A draft needs a body")));
        }
        if let Some(reply_to) = text(b, "replyTo") {
            if ["to", "cc", "subject", "accountId", "replyAll"]
                .iter()
                .any(|k| truthy(b, k))
            {
                return Ok(Err(bad(
                    "An inbox reply takes its recipient and subject from replyTo",
                )));
            }
            if !provider_id(reply_to) {
                return Ok(Err(not_found("Message")));
            }
            if let Some(r) = reply_read_refusal(native, a, "inbox").await? {
                return Ok(Err(r));
            }
            if INBOX_LEVEL > g.max_protection {
                return Ok(Err(above_max(INBOX_LEVEL, g.max_protection)));
            }
            let saved = inbox(
                state,
                a,
                provider,
                crate::routes::email::InboxOp::ReplyDraft {
                    id: reply_to,
                    body: &body,
                },
            )
            .await?;
            note_read(a, INBOX_LEVEL).await?;
            return Ok(Ok(inbox_draft(&saved, provider)));
        }
        if ["accountId", "cc", "replyAll"].iter().any(|k| truthy(b, k)) {
            return Ok(Err(bad("An inbox draft takes to, subject and body")));
        }
        let to = match inbox_recipients(b.get("to")) {
            Ok(to) => to,
            Err(r) => return Ok(Err(r)),
        };
        if to.is_empty() {
            return Ok(Err(bad("A new message needs at least one recipient")));
        }
        if to.len() > octipus_tools::mail::MAX_RECIPIENTS {
            return Ok(Err(bad(format!(
                "A message can have at most {} recipients",
                octipus_tools::mail::MAX_RECIPIENTS
            ))));
        }
        let saved = inbox(
            state,
            a,
            provider,
            crate::routes::email::InboxOp::NewDraft {
                to: &to,
                subject: &clean_subject(b.get("subject")),
                body: &body,
            },
        )
        .await?;
        return Ok(Ok(inbox_draft(&saved, provider)));
    }
    if let Some(r) = mail_module_refusal(native, g, "draft").await? {
        return Ok(Err(r));
    }
    if let Some(r) = space_write_refusal(a).await? {
        return Ok(Err(r));
    }
    let repo = Repo::of(native, a).await;
    let c = match compose(native, a, &repo, b).await? {
        Ok(c) => c,
        Err(r) => return Ok(Err(r)),
    };
    let level = c.level;
    let draft = store_draft(a, &repo, c).await?;
    Ok(Ok(
        json!({"id": draft.id, "source": "mail", "protectionLevel": level}),
    ))
}

/// `ownDraft`: a Mail module draft the package created, within its maxProtection.
async fn own_draft(a: &Authorized, repo: &Repo, id: &str) -> Outcome<MailMessage> {
    let Some(draft) = repo.message(id).await? else {
        return Ok(Err(not_found("Draft")));
    };
    if draft.status != "draft" && draft.status != "failed" {
        return Ok(Err(not_found("Draft")));
    }
    if !item(&a.db, Item::Owns, &a.grant, "mail_draft", "mail", &draft.id).await? {
        return Ok(Err(Refusal::new(
            403,
            "not_created_by_plugin",
            "This package may change only the drafts it created",
        )));
    }
    let level = effective(draft.protection_level);
    if level > a.grant.max_protection {
        return Ok(Err(above_max(level, a.grant.max_protection)));
    }
    Ok(Ok(draft))
}

pub(crate) async fn mail_draft_update(h: Host, Path(id): Path<String>, bytes: Bytes) -> Response {
    let Some(b) = (v::id(&id, 0, 64))
        .then(|| body_of(&bytes, v::mail_draft_update))
        .flatten()
    else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(
        &h,
        "mail.draft.update",
        Some("mail:draft"),
        false,
        |a| async move {
            let native = native(&state)?;
            let out = update_draft(native, &a, &id, &b).await?;
            Ok(answer(out, &[]).detail("draftId", id))
        },
    )
    .await
}

async fn update_draft(native: &Native, a: &Authorized, id: &str, b: &Obj) -> Outcome<Value> {
    if let Some(r) = mail_module_refusal(native, &a.grant, "draft").await? {
        return Ok(Err(r));
    }
    if let Some(r) = space_write_refusal(a).await? {
        return Ok(Err(r));
    }
    let repo = Repo::of(native, a).await;
    let own = match own_draft(a, &repo, id).await? {
        Ok(d) => d,
        Err(r) => return Ok(Err(r)),
    };
    let is_reply = own.in_reply_to.as_deref().is_some_and(|s| !s.is_empty())
        || repo
            .pg()
            .plugin_reply_to(&repo.ctx, &own.id)
            .await
            .map_err(Failure::internal)?
            .is_some();
    if is_reply && (b.contains_key("to") || b.contains_key("cc")) {
        return Ok(Err(bad("A reply keeps its recipients")));
    }
    let recipients = |k: &str| b.get(k).map(|v| parse_recipients(Some(v))).transpose();
    let patch = match (recipients("to"), recipients("cc")) {
        (Err(e), _) | (_, Err(e)) => return Ok(Err(bad(e))),
        (Ok(to), Ok(cc)) => DraftPatch {
            to_addresses: to,
            cc_addresses: cc,
            subject: b.get("subject").map(|s| clean_subject(Some(s))),
            body_text: b.get("body").map(|s| clean_body(Some(s))),
        },
    };
    if patch.to_addresses.is_none()
        && patch.cc_addresses.is_none()
        && patch.subject.is_none()
        && patch.body_text.is_none()
    {
        return Ok(Err(bad("Change at least one of to, cc, subject, body")));
    }
    let Some(updated) = repo
        .pg()
        .update_draft(&repo.ctx, &own.id, patch)
        .await
        .map_err(Failure::internal)?
    else {
        return Ok(Err(not_found("Draft")));
    };
    let stored = effective(own.protection_level);
    let level = a.grant.read_level().max(stored);
    if level > stored {
        repo.pg()
            .raise_protection_level(&repo.ctx, &updated.id, i64::from(level))
            .await
            .map_err(Failure::internal)?;
    }
    Ok(Ok(json!({"id": updated.id, "protectionLevel": level})))
}

/// `sendOwnDraft`: exactly as checked; the item is the package's no more.
async fn send_own(a: &Authorized, repo: &Repo, draft: &MailMessage) -> Outcome<Value> {
    match repo
        .mail
        .send_draft(&repo.ctx, &draft.id, Some(draft))
        .await
    {
        Ok(()) => {
            item(
                &a.db,
                Item::Forget,
                &a.grant,
                "mail_draft",
                "mail",
                &draft.id,
            )
            .await?;
            Ok(Ok(json!({"id": draft.id, "source": "mail"})))
        }
        Err(SendError::Mail(m)) => Ok(Err(Refusal::new(422, "not_sent", format!("Not sent: {m}")))),
        Err(SendError::Other(m)) => Err(Failure::internal(m)),
    }
}

pub(crate) async fn mail_draft_send(h: Host, Path(id): Path<String>) -> Response {
    if !v::id(&id, 0, 64) {
        return invalid();
    }
    let state = Arc::clone(&h.state);
    run(
        &h,
        "mail.draft.send",
        Some("mail:send"),
        false,
        |a| async move {
            let native = native(&state)?;
            let out = send_draft(native, &a, &id).await?;
            Ok(answer(out, &[]).detail("draftId", id))
        },
    )
    .await
}

async fn send_draft(native: &Native, a: &Authorized, id: &str) -> Outcome<Value> {
    let refused = match mail_module_refusal(native, &a.grant, "send").await? {
        Some(r) => Some(r),
        None => send_refusal(&a.grant),
    };
    if let Some(r) = refused {
        return Ok(Err(r));
    }
    if let Some(r) = space_write_refusal(a).await? {
        return Ok(Err(r));
    }
    let repo = Repo::of(native, a).await;
    let own = match own_draft(a, &repo, id).await? {
        Ok(d) => d,
        Err(r) => return Ok(Err(r)),
    };
    if let Some(r) = claim_send(&a.grant) {
        return Ok(Err(r));
    }
    send_own(a, &repo, &own).await
}

pub(crate) async fn mail_send(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::mail_compose) else {
        return invalid();
    };
    let state = Arc::clone(&h.state);
    run(&h, "mail.send", Some("mail:send"), false, |a| async move {
        let native = native(&state)?;
        let out = send_mail(&state, native, &a, &b).await?;
        let details: Vec<(&str, Value)> = match &out {
            Ok(v) => std::iter::once(("source", v["source"].clone()))
                .chain(v["id"].is_string().then(|| ("messageId", v["id"].clone())))
                .collect(),
            Err(_) => Vec::new(),
        };
        Ok(answer(out, &details))
    })
    .await
}

async fn send_mail(
    state: &Arc<AppState>,
    native: &Native,
    a: &Authorized,
    b: &Obj,
) -> Outcome<Value> {
    let g = &a.grant;
    if text(b, "source") == Some("inbox") {
        let provider = match inbox_provider(native, a, "send").await? {
            Ok(p) => p,
            Err(r) => return Ok(Err(r)),
        };
        if let Some(r) = send_refusal(g) {
            return Ok(Err(r));
        }
        if ["replyTo", "cc", "accountId", "replyAll"]
            .iter()
            .any(|k| truthy(b, k))
        {
            return Ok(Err(bad(
                "An inbox send takes one recipient (to), a subject and a body",
            )));
        }
        let to = match inbox_recipients(b.get("to")) {
            Ok(to) => to,
            Err(r) => return Ok(Err(r)),
        };
        if to.len() != 1 {
            return Ok(Err(bad("An inbox send goes to exactly one recipient")));
        }
        let body = clean_body(b.get("body"));
        if js::trim(&body).is_empty() {
            return Ok(Err(bad("A message needs a body")));
        }
        if let Some(r) = claim_send(g) {
            return Ok(Err(r));
        }
        inbox(
            state,
            a,
            provider,
            crate::routes::email::InboxOp::Send {
                to: &to[0],
                subject: &clean_subject(b.get("subject")),
                body: &body,
            },
        )
        .await?;
        return Ok(Ok(
            json!({"id": null, "source": "inbox", "provider": provider}),
        ));
    }
    let refused = match mail_module_refusal(native, g, "send").await? {
        Some(r) => Some(r),
        None => send_refusal(g),
    };
    if let Some(r) = refused {
        return Ok(Err(r));
    }
    if let Some(r) = space_write_refusal(a).await? {
        return Ok(Err(r));
    }
    let repo = Repo::of(native, a).await;
    let c = match compose(native, a, &repo, b).await? {
        Ok(c) => c,
        Err(r) => return Ok(Err(r)),
    };
    // A reply may have raised the call's level (the original it quotes): checked again.
    if let Some(r) = send_refusal(g) {
        return Ok(Err(r));
    }
    if let Some(r) = claim_send(g) {
        return Ok(Err(r));
    }
    let draft = store_draft(a, &repo, c).await?;
    send_own(a, &repo, &draft).await
}
