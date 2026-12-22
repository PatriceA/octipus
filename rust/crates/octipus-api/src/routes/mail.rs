//! `/api/mail/*` (contract tag `mail`, 17 operations): src/api/routes/mail.ts
//! and mail-client.ts over src/core/mail/ (accounts, sync, parse, drafts,
//! send) and the IMAP/POP3 half of src/core/email/imap-mailbox.ts
//! (67921d0e, D14).
//!
//! Every read and write goes through the caller's content scope
//! (`contentRepos(principal).mail`): personally the caller's own mailboxes,
//! in a space its functional mailboxes (members read, editors write and
//! send, owners set them up). An id the scope does not reach is a 404.
//! Drafts and sends run over octipus-tools' [`PgMail`] and [`Mail`].

pub(crate) mod parse;
pub(crate) mod sync;

use std::fmt::Write as _;
use std::sync::Arc;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post};
use octipus_models::js;
use octipus_security::crypto::sha256_hex;
use octipus_security::vault::VaultKeyRow;
use octipus_tools::ToolContext;
use octipus_tools::environment::SpaceRun;
use octipus_tools::mail::pg::{DraftPatch, SystemSecret};
use octipus_tools::mail::{
    Mail, MailAccount, MailDraftWrite, MailHost as _, MailListFilter, MailMessage, PgMail,
    SendError, clean_body, clean_subject, is_mail_address, parse_recipients, pin_mail_host,
    reply_draft,
};
use octipus_tools::session_level::SessionLevels;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::pipeline::{Failure, Principal, Reply, Workspace};
use crate::routes::notifications::query_map;
use crate::routes::sessions::{body_object, repos_can};
use crate::routes::spaces::{Out, Refusal, done};
use crate::routes::vault;
use crate::{AppState, NativeRoute};

type Obj = Map<String, Value>;

const SECURITY: [&str; 3] = ["tls", "starttls", "none"];
const PROTOCOLS: [&str; 2] = ["imap", "pop3"];
const STATUSES: [&str; 5] = ["received", "draft", "sending", "sent", "failed"];
const IMAP_FOLDERS: [(&str, &str); 4] = [
    ("inbox", "received"),
    ("sent", "sent"),
    ("drafts", "draft"),
    ("failed", "failed"),
];
const NOW_MS: &str = "date_trunc('milliseconds', now())";

/// The 17 native routes of the `mail` tag.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("mail"),
    };
    vec![
        (r("GET", "/api/mail/accounts"), get(accounts)),
        (r("POST", "/api/mail/accounts"), post(create_account)),
        (r("PATCH", "/api/mail/accounts/{id}"), patch(update_account)),
        (
            r("DELETE", "/api/mail/accounts/{id}"),
            delete(delete_account),
        ),
        (r("POST", "/api/mail/accounts/{id}/sync"), post(sync_now)),
        (
            r("POST", "/api/mail/accounts/{id}/test"),
            post(test_account),
        ),
        (r("GET", "/api/mail/client/messages"), get(client_list)),
        (
            r("POST", "/api/mail/client/messages/batch"),
            post(client_batch),
        ),
        (r("GET", "/api/mail/client/messages/{id}"), get(client_read)),
        (r("POST", "/api/mail/drafts"), post(create_draft)),
        (r("DELETE", "/api/mail/drafts/{id}"), delete(delete_draft)),
        (r("PATCH", "/api/mail/drafts/{id}"), patch(update_draft)),
        (r("POST", "/api/mail/drafts/{id}/send"), post(send_draft)),
        (r("GET", "/api/mail/messages"), get(messages)),
        (r("GET", "/api/mail/messages/{id}"), get(message)),
        (r("PATCH", "/api/mail/messages/{id}"), patch(set_unread)),
        (
            r("GET", "/api/mail/messages/{id}/attachments/{index}"),
            get(attachment),
        ),
    ]
}

// ── Answers ─────────────────────────────────────────────────────────────

fn status(code: StatusCode, error: &str) -> Reply {
    Reply::status(code, json!({ "error": error }))
}

fn invalid<T>() -> Out<T> {
    Err(Refusal::Fail(Failure::Validation("request".into())))
}

fn not_authenticated() -> Refusal {
    Refusal::Reply(status(StatusCode::UNAUTHORIZED, "Not authenticated"))
}

/// What `refused(err)` answers for a thrown error other than a `SpaceError`.
enum MailErr {
    /// `MailInputError` / `MailHostError`: 400.
    Input(String),
    /// `MailSendError` with its code.
    Send(&'static str, String),
    Space(&'static str, String),
    /// Anything else: logged, 500 `The mail request failed`.
    Other(String),
}

impl From<Refusal> for MailErr {
    fn from(r: Refusal) -> Self {
        match r {
            Refusal::Space(c, m) => Self::Space(c, m),
            Refusal::Fail(f) => Self::Other(f.to_string()),
            Refusal::Reply(_) => Self::Other("unexpected reply".into()),
        }
    }
}

impl From<Failure> for MailErr {
    fn from(f: Failure) -> Self {
        Self::Other(f.to_string())
    }
}

impl From<sqlx::Error> for MailErr {
    fn from(e: sqlx::Error) -> Self {
        Self::Other(e.to_string())
    }
}

/// `refused(err, set)`.
fn refused(e: MailErr) -> Out<Reply> {
    match e {
        MailErr::Space(c, m) => Err(Refusal::Space(c, m)),
        MailErr::Input(m) => Ok(status(StatusCode::BAD_REQUEST, &m)),
        MailErr::Send(code, m) => Ok(status(
            match code {
                "not_found" => StatusCode::NOT_FOUND,
                "invalid" => StatusCode::BAD_REQUEST,
                _ => StatusCode::BAD_GATEWAY,
            },
            &m,
        )),
        MailErr::Other(m) => {
            tracing::error!(err = m, "mail: request failed");
            Ok(status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The mail request failed",
            ))
        }
    }
}

// ── The content scope ───────────────────────────────────────────────────

/// `contentRepos(principal).mail` of one request.
pub(crate) struct Repo<'a> {
    state: &'a AppState,
    db: &'a PgPool,
    p: &'a Principal,
    user: String,
    /// `$2`: the personal workspace or the space.
    ws: Option<String>,
    space: Option<(String, bool)>,
}

impl<'a> Repo<'a> {
    pub(crate) fn of(state: &'a AppState, p: &'a Principal) -> Out<Self> {
        let user = p.user.as_ref().ok_or_else(not_authenticated)?.id.clone();
        let db = state.db()?;
        let (ws, space) = match &p.workspace {
            Some(Workspace::Personal { id }) => (Some(id.clone()), None),
            Some(Workspace::Shared { id, role, .. }) => {
                (Some(id.clone()), Some((role.clone(), role == "guest")))
            }
            None => (None, None),
        };
        Ok(Self {
            state,
            db,
            p,
            user,
            ws,
            space,
        })
    }

    /// `scope.shared(t)`: `$1` the user, `$2` the workspace.
    fn rows(&self, t: &str) -> String {
        match &self.space {
            None => format!(
                "{t}.user_id = $1::uuid
                 AND ($2::uuid IS NULL OR {t}.workspace_id = $2::uuid OR {t}.workspace_id IS NULL)
                 AND ({t}.workspace_id IS NULL OR NOT EXISTS (SELECT 1 FROM workspaces sw WHERE sw.id = {t}.workspace_id AND sw.kind = 'shared'))"
            ),
            // A guest reaches no mailbox (S6).
            Some((_, guest)) => format!(
                "{t}.workspace_id = $2::uuid AND $1::uuid IS NOT NULL{}",
                if *guest { " AND FALSE" } else { "" }
            ),
        }
    }

    /// `assertManage()`: in a space its owners only.
    fn assert_manage(&self) -> Out<()> {
        if self.space.is_some() {
            repos_can(self.p, "manage_space")?;
        }
        Ok(())
    }

    fn can(&self, action: &str) -> Out<()> {
        repos_can(self.p, action)
    }

    /// One JSON row per result; `$1` user, `$2` workspace, then `binds`.
    async fn json(&self, sql: String, binds: &[Option<&str>]) -> Result<Vec<Value>, Failure> {
        let mut q = sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
            .bind(&self.user)
            .bind(self.ws.as_deref());
        for b in binds {
            q = q.bind(*b);
        }
        q.fetch_all(self.db)
            .await?
            .iter()
            .map(|t| serde_json::from_str(t).map_err(|e| Failure::internal(e.to_string())))
            .collect()
    }

    /// The tool context [`PgMail`] reads the same scope through.
    fn ctx(&self) -> ToolContext {
        let ws = self.ws.clone();
        ToolContext {
            user_id: self.user.clone(),
            workspace_id: ws.clone(),
            in_space: self.space.is_some(),
            space: self.space.as_ref().and(ws).map(|w| SpaceRun {
                workspace_id: w,
                github_token: None,
                may_write: false,
                author: None,
                guest_folders: None,
            }),
            ..ToolContext::default()
        }
    }

    async fn mail(&self) -> Result<Mail<PgMail>, Failure> {
        tool_mail(self.state, self.db).await
    }

    // ── accounts ──

    async fn account_row(&self, id: &str) -> Result<Option<Value>, Failure> {
        if !is_uuid(id) {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {} FROM mail_accounts a WHERE a.id = $3::uuid AND {} LIMIT 1",
            *ACCOUNT_ROW,
            self.rows("a")
        );
        Ok(self.json(sql, &[Some(id)]).await?.pop())
    }

    async fn views(&self, id: Option<&str>) -> Result<Vec<Value>, Failure> {
        let sql = format!(
            "SELECT {} FROM mail_accounts a WHERE {} AND ($3::uuid IS NULL OR a.id = $3::uuid)
             ORDER BY a.label",
            *ACCOUNT_VIEW,
            self.rows("a")
        );
        self.json(sql, &[id]).await
    }

    // ── messages ──

    async fn message(&self, id: &str) -> Result<Option<MailMessage>, Failure> {
        let mail = self.mail().await?;
        mail.host()
            .message(&self.ctx(), id)
            .await
            .map_err(Failure::internal)
    }

    /// `raw(id)`: the kept source of a message the scope reaches.
    async fn raw(&self, id: &str) -> Result<Option<Vec<u8>>, Failure> {
        if !is_uuid(id) {
            return Ok(None);
        }
        let sql = format!(
            "SELECT r.raw FROM mail_messages m JOIN mail_raw r ON r.message_id = m.id
             WHERE m.id = $3::uuid AND {} LIMIT 1",
            self.rows("m")
        );
        Ok(sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(&self.user)
            .bind(self.ws.as_deref())
            .bind(id)
            .fetch_optional(self.db)
            .await?)
    }

    async fn raw_kept(&self, m: &MailMessage) -> Result<bool, Failure> {
        if m.attachments.is_empty() {
            return Ok(false);
        }
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM mail_messages m JOIN mail_raw r ON r.message_id = m.id
             WHERE m.id = $3::uuid AND {})",
            self.rows("m")
        );
        Ok(sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(&self.user)
            .bind(self.ws.as_deref())
            .bind(&m.id)
            .fetch_one(self.db)
            .await?)
    }

    /// `setUnread(id, unread)`: received mail only.
    pub(crate) async fn set_unread(&self, id: &str, unread: bool) -> Out<Option<MailMessage>> {
        self.can("write")?;
        if !is_uuid(id) {
            return Ok(None);
        }
        let sql = format!(
            "UPDATE mail_messages AS m SET unread = $4, updated_at = {NOW_MS}
             WHERE m.id = $3::uuid AND m.status = 'received' AND {} RETURNING {}",
            self.rows("m"),
            *MESSAGE_JSON
        );
        let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(&self.user)
            .bind(self.ws.as_deref())
            .bind(id)
            .bind(unread)
            .fetch_optional(self.db)
            .await?;
        row.map(|t| serde_json::from_str(&t))
            .transpose()
            .map_err(|e| Refusal::Fail(Failure::internal(e.to_string())))
    }

    async fn unread_count(&self, account: &str) -> Result<i64, Failure> {
        let sql = format!(
            "SELECT count(*)::int8 FROM mail_messages m WHERE m.account_id = $3::uuid
               AND m.status = 'received' AND m.unread AND {}",
            self.rows("m")
        );
        Ok(sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(&self.user)
            .bind(self.ws.as_deref())
            .bind(account)
            .fetch_one(self.db)
            .await?)
    }
}

/// The mail tool over [`PgMail`] with this install's vault and
/// `emailChannel.accountId` (shared by the routes and the email channel).
pub(crate) async fn tool_mail(state: &AppState, db: &PgPool) -> Result<Mail<PgMail>, Failure> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let keys = native.vault_keys().await.ok();
    let vault_db = db.clone();
    let secret: SystemSecret = Box::new(move |name| {
        let (db, keys) = (vault_db.clone(), keys.clone());
        Box::pin(async move {
            vault::get_by_name(&db, keys.as_ref()?, "system", &name)
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(%err, "Failed to retrieve system secret");
                    None
                })
        })
    });
    let channel = native.settings().current().await.and_then(|settings| {
        settings
            .service
            .get("emailChannel.accountId")
            .and_then(Value::as_str)
            .map(octipus_models::js::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    });
    Ok(Mail::new(PgMail::new(
        db.clone(),
        Arc::new(SessionLevels::new(db.clone(), false)),
        secret,
        Box::new(move || channel.clone()),
    )))
}

fn is_uuid(s: &str) -> bool {
    crate::pipeline::workspace::is_uuid(s)
}

fn iso(col: &str) -> String {
    format!(r#"to_char({col} AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')"#)
}

/// Every account column (alias `a`): what the routes and the sync read.
static ACCOUNT_ROW: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "json_build_object('id', a.id, 'userId', a.user_id, 'workspaceId', a.workspace_id,
           'label', a.label, 'address', a.address, 'displayName', a.display_name, 'protocol', a.protocol,
           'incoming', a.incoming, 'outgoing', a.outgoing, 'folder', a.folder, 'enabled', a.enabled,
           'localNetwork', a.local_network, 'fileAttachments', a.file_attachments,
           'defaultProtectionLevel', a.default_protection_level, 'syncState', a.sync_state,
           'lastSyncAt', a.last_sync_at::text, 'lastError', a.last_error, 'failures', a.failures,
           'createdAt', {}, 'updatedAt', a.updated_at::text)::text",
        iso("a.created_at")
    )
});

/// `accountViews([row])[0]` (alias `a`); `passwordSet` from the vault's system rows.
static ACCOUNT_VIEW: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let set = |side: &str| {
        format!(
            "EXISTS (SELECT 1 FROM vault v WHERE v.user_id = 'system' AND v.scope = 'system' AND v.is_active
               AND v.name = 'mail:' || a.id::text || ':{side}')"
        )
    };
    format!(
        "json_build_object('id', a.id, 'workspaceId', a.workspace_id, 'label', a.label, 'address', a.address,
           'displayName', a.display_name, 'protocol', a.protocol, 'incoming', a.incoming, 'outgoing', a.outgoing,
           'folder', a.folder, 'enabled', a.enabled, 'fileAttachments', a.file_attachments,
           'defaultProtectionLevel', a.default_protection_level,
           'passwordSet', json_build_object('incoming', {}, 'outgoing', {}),
           'lastSyncAt', {}, 'lastError', a.last_error, 'createdAt', {})::text",
        set("incoming"),
        set("outgoing"),
        iso("a.last_sync_at"),
        iso("a.created_at")
    )
});

/// A `mail_messages` row (alias `m`) as [`MailMessage`] JSON (pg.rs's shape).
static MESSAGE_JSON: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "json_build_object('id', m.id, 'accountId', m.account_id, 'status', m.status,
           'fromAddress', m.from_address, 'toAddresses', m.to_addresses,
           'ccAddresses', m.cc_addresses, 'replyTo', m.reply_to, 'subject', m.subject,
           'snippet', m.snippet, 'bodyText', m.body_text, 'bodyHtml', m.body_html, 'date', {},
           'unread', m.unread, 'attachments', m.attachments, 'protectionLevel', m.protection_level,
           'messageIdHeader', m.message_id_header, 'inReplyTo', m.in_reply_to,
           'references', m.\"references\", 'error', m.error)::text",
        iso("m.date")
    )
});

// ── Views ───────────────────────────────────────────────────────────────

/// `mailDraftRevision`.
fn revision(m: &MailMessage) -> String {
    let parts = json!([
        m.to_addresses,
        m.cc_addresses,
        m.subject,
        m.body_text,
        m.body_html,
        m.in_reply_to,
        m.references
    ]);
    sha256_hex(parts.to_string().as_bytes())
}

/// `messageSummary`.
fn summary(m: &MailMessage) -> Value {
    json!({
        "id": m.id, "accountId": m.account_id, "status": m.status, "from": m.from_address,
        "to": m.to_addresses, "subject": m.subject, "snippet": m.snippet, "date": m.date,
        "unread": m.unread, "hasAttachments": !m.attachments.is_empty(),
        "protectionLevel": m.protection_level,
    })
}

/// `messageView`.
fn view(m: &MailMessage, raw_kept: bool) -> Value {
    let mut out = Map::new();
    out.insert("revision".into(), Value::String(revision(m)));
    if let Value::Object(s) = summary(m) {
        out.extend(s);
    }
    let attachments: Vec<Value> = m
        .attachments
        .iter()
        .enumerate()
        .map(|(i, a)| json!({ "index": i, "filename": a.filename, "contentType": a.content_type, "size": a.size }))
        .collect();
    for (k, v) in [
        ("cc", json!(m.cc_addresses)),
        ("messageIdHeader", json!(m.message_id_header)),
        ("inReplyTo", json!(m.in_reply_to)),
        ("text", json!(m.body_text)),
        ("html", json!(m.body_html)),
        ("attachments", json!(attachments)),
        ("rawKept", json!(raw_kept)),
        ("error", json!(m.error)),
    ] {
        out.insert(k.into(), v);
    }
    Value::Object(out)
}

// ── Request shapes (TypeBox) ────────────────────────────────────────────

fn str_max(v: Option<&Value>, max: usize) -> Result<Option<&str>, ()> {
    match v {
        None => Ok(None),
        Some(Value::String(s)) if js::utf16_len(s) <= max => Ok(Some(s)),
        _ => Err(()),
    }
}

/// `t.Optional(t.Union([t.String({ maxLength }), t.Null()]))`: absent `None`, null `Some(None)`.
#[allow(clippy::option_option)]
fn nullable(v: Option<&Value>, max: usize) -> Result<Option<Option<&str>>, ()> {
    match v {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if js::utf16_len(s) <= max => Ok(Some(Some(s))),
        _ => Err(()),
    }
}

#[allow(clippy::cast_precision_loss)] // bounds of a few thousand
fn int_in(v: &Value, lo: i64, hi: i64) -> bool {
    v.as_i64().is_some_and(|n| (lo..=hi).contains(&n))
        || v.as_f64()
            .is_some_and(|f| f.fract() == 0.0 && f >= lo as f64 && f <= hi as f64)
}

fn server_ok(v: &Value) -> bool {
    let Value::Object(o) = v else { return false };
    o.get("host")
        .and_then(Value::as_str)
        .is_some_and(|h| (1..=253).contains(&js::utf16_len(h)))
        && o.get("port").is_some_and(|p| int_in(p, 1, 65535))
        && o.get("security")
            .and_then(Value::as_str)
            .is_some_and(|s| SECURITY.contains(&s))
        && str_max(o.get("username"), 320).is_ok()
}

/// `ACCOUNT_FIELDS` (+ `address`, `incoming`).
fn account_body_ok(b: &Obj, create: bool) -> bool {
    let opt_bool = |k: &str| b.get(k).is_none_or(Value::is_boolean);
    (if create {
        b.get("address")
            .and_then(Value::as_str)
            .is_some_and(|a| js::utf16_len(a) <= 320)
            && b.get("incoming").is_some_and(server_ok)
    } else {
        str_max(b.get("address"), 320).is_ok() && b.get("incoming").is_none_or(server_ok)
    }) && str_max(b.get("label"), 100).is_ok()
        && nullable(b.get("displayName"), 100).is_ok()
        && b.get("protocol")
            .is_none_or(|p| p.as_str().is_some_and(|p| PROTOCOLS.contains(&p)))
        && b.get("outgoing")
            .is_none_or(|o| o.is_null() || server_ok(o))
        && str_max(b.get("folder"), 200).is_ok()
        && opt_bool("enabled")
        && opt_bool("fileAttachments")
        && b.get("defaultProtectionLevel")
            .is_none_or(|l| l.is_null() || int_in(l, 1, 4))
        && b.get("passwords").is_none_or(|p| {
            p.as_object().is_some_and(|p| {
                nullable(p.get("incoming"), 1000).is_ok()
                    && nullable(p.get("outgoing"), 1000).is_ok()
            })
        })
}

/// `RECIPIENTS`.
fn recipients_ok(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(Value::String(s)) => js::utf16_len(s) <= 20_000,
        Some(Value::Array(a)) => {
            a.len() <= 100
                && a.iter()
                    .all(|s| s.as_str().is_some_and(|s| js::utf16_len(s) <= 400))
        }
        _ => false,
    }
}

fn id_ok(id: &str) -> Out<()> {
    if js::utf16_len(id) > 64 {
        return invalid();
    }
    Ok(())
}

fn body(bytes: &Bytes) -> Out<Obj> {
    Ok(body_object(bytes)?)
}

/// The query as `Object.fromEntries`, every key within its `maxLength`.
fn query(
    raw: Option<&str>,
    limits: &[(&str, usize)],
) -> Out<std::collections::HashMap<String, String>> {
    let q = query_map(raw);
    for (k, max) in limits {
        if q.get(*k).is_some_and(|v| js::utf16_len(v) > *max) {
            return invalid();
        }
    }
    Ok(q)
}

// ── Accounts (accounts.ts) ──────────────────────────────────────────────

fn mail_input(m: impl Into<String>) -> MailErr {
    MailErr::Input(m.into())
}

/// `server(input, address, side)`.
fn server(input: &Value, address: &str, side: &str) -> Result<Value, MailErr> {
    let host = js::trim(input["host"].as_str().unwrap_or_default()).to_lowercase();
    if host.is_empty() || js::utf16_len(&host) > 253 {
        return Err(mail_input(format!("The {side} host is missing")));
    }
    let port = input["port"].as_f64().unwrap_or(0.0);
    if port.fract() != 0.0 || !(1.0..=65535.0).contains(&port) {
        return Err(mail_input(format!("The {side} port is not valid")));
    }
    let security = input["security"].as_str().unwrap_or_default();
    if !SECURITY.contains(&security) {
        return Err(mail_input(format!(
            "The {side} security must be one of {}",
            SECURITY.join(", ")
        )));
    }
    let username = js::trim(input["username"].as_str().unwrap_or_default());
    let username = if username.is_empty() {
        address
    } else {
        username
    };
    if js::utf16_len(username) > 320 || username.contains(['\r', '\n']) {
        return Err(mail_input(format!("The {side} user name is not valid")));
    }
    #[allow(clippy::cast_possible_truncation)]
    Ok(json!({ "host": host, "port": port as i64, "security": security, "username": username }))
}

fn cut(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n)]
}

/// `displayName?.replace(/[\r\n"<>]+/g, ' ').trim().slice(0, 100) || null`.
fn display_name(v: Option<&str>) -> Option<String> {
    let replaced: String = v?
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '"' | '<' | '>') {
                '\u{1}'
            } else {
                c
            }
        })
        .collect();
    let mut out = String::new();
    for c in replaced.chars() {
        if c == '\u{1}' {
            if !out.ends_with('\u{1}') {
                out.push('\u{1}');
            }
        } else {
            out.push(c);
        }
    }
    let out = out.replace('\u{1}', " ");
    let s = cut(js::trim(&out), 100);
    (!s.is_empty()).then(|| s.to_owned())
}

/// `accountWrite(input, admin)`: the checked row, `localNetwork` decided.
async fn account_write(input: &Obj, admin: bool) -> Result<Obj, MailErr> {
    let address = js::trim(
        input
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    if !is_mail_address(address) {
        return Err(mail_input("The address is not an email address"));
    }
    let label = js::trim(
        input
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let label = if label.is_empty() { address } else { label };
    let protocol = input
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("imap");
    if !PROTOCOLS.contains(&protocol) {
        return Err(mail_input(format!(
            "The protocol must be one of {}",
            PROTOCOLS.join(", ")
        )));
    }
    let Some(incoming) = input.get("incoming").filter(|v| !v.is_null()) else {
        return Err(mail_input("The incoming server is missing"));
    };
    let incoming = server(incoming, address, "incoming")?;
    let outgoing = match input.get("outgoing").filter(|v| !v.is_null()) {
        Some(o) => Some(server(o, address, "outgoing")?),
        None => None,
    };
    let folder = if protocol == "imap" {
        let f = js::trim(
            input
                .get("folder")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        if f.is_empty() { "INBOX" } else { f }
    } else {
        "INBOX"
    };
    if js::utf16_len(folder) > 200 || folder.contains(['\r', '\n']) {
        return Err(mail_input("The folder name is not valid"));
    }
    // `localNetworkFor`: an admin's save allows the local network.
    let mut local = false;
    for s in std::iter::once(&incoming).chain(outgoing.as_ref()) {
        let host = s["host"].as_str().unwrap_or_default();
        let pinned = pin_mail_host(host, s["security"].as_str().unwrap_or_default(), admin)
            .await
            .map_err(MailErr::Input)?;
        local |= pinned.local;
    }
    let mut w = Obj::new();
    w.insert("label".into(), json!(cut(label, 100)));
    w.insert("address".into(), json!(address));
    w.insert(
        "displayName".into(),
        json!(display_name(
            input.get("displayName").and_then(Value::as_str)
        )),
    );
    w.insert("protocol".into(), json!(protocol));
    w.insert("incoming".into(), incoming);
    w.insert("outgoing".into(), json!(outgoing));
    w.insert("folder".into(), json!(folder));
    w.insert(
        "enabled".into(),
        json!(
            input
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        ),
    );
    w.insert(
        "fileAttachments".into(),
        json!(
            input
                .get("fileAttachments")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        ),
    );
    w.insert(
        "defaultProtectionLevel".into(),
        input
            .get("defaultProtectionLevel")
            .cloned()
            .unwrap_or(Value::Null),
    );
    w.insert("localNetwork".into(), json!(local));
    Ok(w)
}

/// `passwordsOf`: `""` is not given, `null` removes.
#[allow(clippy::option_option)]
fn passwords_of(b: &Obj) -> [Option<Option<String>>; 2] {
    let p = b.get("passwords").and_then(Value::as_object);
    ["incoming", "outgoing"].map(|side| match p.and_then(|p| p.get(side)) {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => Some(v.as_str().map(str::to_owned)),
    })
}

/// `setMailPassword(id, side, value)`: the vault's system secret, or its removal.
async fn set_password(
    state: &AppState,
    id: &str,
    side: &str,
    value: Option<&str>,
) -> Result<(), MailErr> {
    let db = state.db()?;
    let name = format!("mail:{id}:{side}");
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return delete_passwords(db, id, &[side])
            .await
            .map_err(MailErr::from);
    };
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| MailErr::Other("native route without a database".into()))?;
    let keys = native.vault_keys().await?;
    let description = format!("Mail account {side} password");
    let tags = || Some(vec!["system".to_owned(), "mail".to_owned()]);
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT id::text, credential_type::text FROM vault
         WHERE name = $1 AND user_id = 'system' AND scope = 'system' AND is_active LIMIT 1",
    )
    .bind(&name)
    .fetch_optional(db)
    .await?;
    if let Some((row_id, kind)) = existing {
        if kind == "login" {
            return Err(MailErr::Other(
                "Use Login settings to change a login username or password".into(),
            ));
        }
        let row = VaultKeyRow {
            scope: "system",
            user_id: "system",
            workspace_id: None,
        };
        let ct = Some(vault::sealed(&keys, row, value, true)?);
        vault::update_row(
            db,
            "system",
            &row_id,
            ct,
            Some(&description),
            [tags(), None, None],
            vault::Expiry::Unset,
        )
        .await?;
        return Ok(());
    }
    let owner = vault::Owner {
        user: "system",
        scope: "system",
        workspace: None,
    };
    vault::store(
        db,
        &keys,
        owner,
        &name,
        value,
        "api_key",
        Some(&description),
        [tags(), None, None],
        vault::Expiry::Unset,
    )
    .await?;
    Ok(())
}

/// `deleteMailPasswords(id, sides)`: each stored row deactivated and audited.
async fn delete_passwords(db: &PgPool, id: &str, sides: &[&str]) -> Result<(), Failure> {
    let names: Vec<String> = sides.iter().map(|s| format!("mail:{id}:{s}")).collect();
    let ids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE vault SET is_active = false, updated_at = {NOW_MS}
         WHERE user_id = 'system' AND scope = 'system' AND is_active AND name = ANY($1) RETURNING id::text"
    )))
    .bind(&names)
    .fetch_all(db)
    .await?;
    for row in ids {
        vault::audit(db, "system", "credential_deleted", &row, None).await?;
    }
    Ok(())
}

/// `pruneOrphanMailPasswords`: passwords whose account is gone.
pub(crate) async fn prune_orphan_passwords(db: &PgPool) -> Result<u64, Failure> {
    let ids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE vault v SET is_active = false, updated_at = {NOW_MS}
         WHERE v.user_id = 'system' AND v.scope = 'system' AND v.is_active
           AND v.name ~ '^mail:[0-9a-f-]{{36}}:(incoming|outgoing)$'
           AND NOT EXISTS (SELECT 1 FROM mail_accounts a WHERE a.id::text = substring(v.name from 6 for 36))
         RETURNING v.id::text"
    )))
    .fetch_all(db)
    .await?;
    for row in &ids {
        vault::audit(db, "system", "credential_deleted", row, None).await?;
    }
    Ok(ids.len() as u64)
}

const ACCOUNT_COLUMNS: [(&str, &str, &str); 11] = [
    ("label", "label", ""),
    ("address", "address", ""),
    ("displayName", "display_name", ""),
    ("protocol", "protocol", ""),
    ("incoming", "incoming", "::jsonb"),
    ("outgoing", "outgoing", "::jsonb"),
    ("folder", "folder", ""),
    ("enabled", "enabled", "::boolean"),
    ("fileAttachments", "file_attachments", "::boolean"),
    (
        "defaultProtectionLevel",
        "default_protection_level",
        "::int2",
    ),
    ("localNetwork", "local_network", "::boolean"),
];

/// A JSON value as the text bind of its column.
fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

async fn create_account_inner(repo: &Repo<'_>, b: &Obj) -> Result<Value, MailErr> {
    // The role first: hosts are resolved only for someone who may set the account up.
    repo.assert_manage()?;
    let w = account_write(b, repo.p.is_admin()).await?;
    let cols = ACCOUNT_COLUMNS.map(|c| c.1).join(", ");
    let vals = (0..ACCOUNT_COLUMNS.len())
        .map(|i| format!("${}{}", i + 3, ACCOUNT_COLUMNS[i].2))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT INTO mail_accounts (user_id, workspace_id, {cols}) VALUES ($1::uuid, $2::uuid, {vals}) RETURNING id::text"
    );
    let mut q = sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
        .bind(&repo.user)
        .bind(repo.ws.as_deref());
    for (key, ..) in ACCOUNT_COLUMNS {
        q = q.bind(text_of(&w[key]));
    }
    let id = q.fetch_one(repo.db).await?;
    let [incoming, outgoing] = passwords_of(b);
    let saved = async {
        if let Some(Some(p)) = &incoming {
            set_password(repo.state, &id, "incoming", Some(p)).await?;
        }
        if let Some(Some(p)) = &outgoing {
            set_password(repo.state, &id, "outgoing", Some(p)).await?;
        }
        Ok::<(), MailErr>(())
    }
    .await;
    if let Err(e) = saved {
        let _ = sqlx::query("DELETE FROM mail_accounts WHERE id = $1::uuid")
            .bind(&id)
            .execute(repo.db)
            .await;
        return Err(e);
    }
    repo.views(Some(&id))
        .await?
        .pop()
        .ok_or_else(|| MailErr::Other("created account not readable".into()))
}

/// `updateMailAccount`: fields not given stay; a connection change is
/// checked like a new account and starts the sync over.
#[allow(clippy::too_many_lines)] // updateMailAccount step by step
async fn update_account_inner(
    repo: &Repo<'_>,
    id: &str,
    b: &Obj,
) -> Result<Option<Value>, MailErr> {
    let Some(current) = repo.account_row(id).await? else {
        return Ok(None);
    };
    repo.assert_manage()?;
    let given = |k: &str| b.get(k).is_some();
    let connection = ["address", "protocol", "incoming", "outgoing", "folder"]
        .iter()
        .any(|k| given(k));
    let mut next = Obj::new();
    for (key, ..) in ACCOUNT_COLUMNS {
        next.insert(key.into(), current[key].clone());
    }
    if connection {
        let mut merged = Obj::new();
        for key in [
            "label",
            "address",
            "displayName",
            "protocol",
            "incoming",
            "outgoing",
            "folder",
            "enabled",
            "fileAttachments",
            "defaultProtectionLevel",
        ] {
            // `input.x ?? current.x` (`!== undefined` for the nullable ones).
            let nullable = matches!(key, "displayName" | "outgoing" | "defaultProtectionLevel");
            let v = match b.get(key) {
                Some(v) if nullable || !v.is_null() => v.clone(),
                _ => current[key].clone(),
            };
            merged.insert(key.into(), v);
        }
        next = account_write(&merged, repo.p.is_admin()).await?;
    } else {
        if let Some(l) = b.get("label").and_then(Value::as_str) {
            let l = cut(js::trim(l), 100);
            next.insert(
                "label".into(),
                json!(if l.is_empty() {
                    current["address"].clone()
                } else {
                    json!(l)
                }),
            );
        }
        if let Some(d) = b.get("displayName") {
            next.insert("displayName".into(), json!(display_name(d.as_str())));
        }
        for k in ["enabled", "fileAttachments", "defaultProtectionLevel"] {
            if let Some(v) = b.get(k) {
                next.insert(k.into(), v.clone());
            }
        }
    }
    let servers_changed = connection
        && json!([next["protocol"], next["incoming"], next["folder"]])
            != json!([current["protocol"], current["incoming"], current["folder"]]);
    let sets = ACCOUNT_COLUMNS
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{} = ${}{}", c.1, i + 4, c.2))
        .collect::<Vec<_>>()
        .join(", ");
    let reset = if servers_changed {
        ", sync_state = '{}'::jsonb, failures = 0, last_error = NULL"
    } else {
        ""
    };
    let sql = format!(
        "UPDATE mail_accounts AS a SET {sets}{reset}, updated_at = {NOW_MS}
         WHERE a.id = $3::uuid AND {} RETURNING {}",
        repo.rows("a"),
        *ACCOUNT_ROW
    );
    let mut q = sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
        .bind(&repo.user)
        .bind(repo.ws.as_deref())
        .bind(id);
    for (key, ..) in ACCOUNT_COLUMNS {
        q = q.bind(text_of(&next[key]));
    }
    let Some(row) = q.fetch_optional(repo.db).await? else {
        return Ok(None);
    };
    let row: Value = serde_json::from_str(&row).map_err(|e| MailErr::Other(e.to_string()))?;
    // A password goes only to the server it was entered for.
    let moved = |a: &Value, b: &Value| {
        !a.is_null()
            && (b.is_null()
                || a["host"] != b["host"]
                || a["port"] != b["port"]
                || a["username"] != b["username"])
    };
    let [incoming, outgoing] = passwords_of(b);
    for (side, given) in [("incoming", incoming), ("outgoing", outgoing)] {
        let value = match given {
            Some(v) => Some(v),
            None if moved(&current[side], &row[side]) => Some(None),
            None => None,
        };
        if let Some(v) = value {
            set_password(repo.state, id, side, v.as_deref()).await?;
        }
    }
    Ok(repo.views(Some(id)).await?.pop())
}

// ── Handlers ────────────────────────────────────────────────────────────

type Handled = Result<Reply, Failure>;

/// `GET /api/mail/accounts`.
pub(crate) async fn accounts(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Handled {
    done(
        async {
            let repo = Repo::of(&state, &p)?;
            Ok(Reply::ok(json!(repo.views(None).await?)))
        }
        .await,
    )
}

/// `POST /api/mail/accounts`.
pub(crate) async fn create_account(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Handled {
    done(
        async {
            let b = body(&bytes)?;
            if !account_body_ok(&b, true) {
                return invalid();
            }
            let repo = Repo::of(&state, &p)?;
            match create_account_inner(&repo, &b).await {
                Ok(v) => Ok(Reply::status(StatusCode::CREATED, v)),
                Err(e) => refused(e),
            }
        }
        .await,
    )
}

/// `PATCH /api/mail/accounts/{id}`.
pub(crate) async fn update_account(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Handled {
    done(
        async {
            id_ok(&id)?;
            let b = body(&bytes)?;
            if !account_body_ok(&b, false) {
                return invalid();
            }
            let repo = Repo::of(&state, &p)?;
            match update_account_inner(&repo, &id, &b).await {
                Ok(Some(v)) => Ok(Reply::ok(v)),
                Ok(None) => Ok(status(StatusCode::NOT_FOUND, "Mail account not found")),
                Err(e) => refused(e),
            }
        }
        .await,
    )
}

/// `DELETE /api/mail/accounts/{id}`.
pub(crate) async fn delete_account(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Handled {
    done(
        async {
            id_ok(&id)?;
            let repo = Repo::of(&state, &p)?;
            let removed = async {
                repo.assert_manage()?;
                if !is_uuid(&id) {
                    return Ok(false);
                }
                let sql = format!(
                    "DELETE FROM mail_accounts a WHERE a.id = $3::uuid AND {} RETURNING a.id::text",
                    repo.rows("a")
                );
                let gone: Option<String> = sqlx::query_scalar(AssertSqlSafe(sql))
                    .bind(&repo.user)
                    .bind(repo.ws.as_deref())
                    .bind(&id)
                    .fetch_optional(repo.db)
                    .await?;
                if gone.is_some() {
                    delete_passwords(repo.db, &id, &["incoming", "outgoing"]).await?;
                }
                Ok::<bool, MailErr>(gone.is_some())
            }
            .await;
            match removed {
                Ok(true) => Ok(Reply::ok(json!({ "deleted": true }))),
                Ok(false) => Ok(status(StatusCode::NOT_FOUND, "Mail account not found")),
                Err(e) => refused(e),
            }
        }
        .await,
    )
}

/// `POST /api/mail/accounts/{id}/test`: log in with the stored passwords.
pub(crate) async fn test_account(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Handled {
    done(
        async {
            id_ok(&id)?;
            let repo = Repo::of(&state, &p)?;
            let Some(row) = repo.account_row(&id).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Mail account not found"));
            };
            repo.assert_manage()?;
            let account: MailAccount =
                serde_json::from_value(row).map_err(|e| Failure::internal(e.to_string()))?;
            let mail = repo.mail().await?;
            let tested = octipus_tools::mail::connect::test_mail_account(mail.host(), &account)
                .await
                .map_err(Failure::internal)?;
            Ok(Reply::ok(json!(tested)))
        }
        .await,
    )
}

/// `POST /api/mail/accounts/{id}/sync`: fetch new mail now.
pub(crate) async fn sync_now(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Handled {
    done(
        async {
            id_ok(&id)?;
            let repo = Repo::of(&state, &p)?;
            repo.can("write")?;
            let Some(row) = repo.account_row(&id).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Mail account not found"));
            };
            let account: sync::SyncAccount =
                serde_json::from_value(row).map_err(|e| Failure::internal(e.to_string()))?;
            let now = chrono::Utc::now().timestamp_millis();
            Ok(Reply::ok(sync::sync_account(&state, &account, now).await))
        }
        .await,
    )
}

/// `GET /api/mail/messages`.
pub(crate) async fn messages(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Handled {
    done(
        async {
            let q = query(
                raw.as_deref(),
                &[
                    ("account", 64),
                    ("unread", 5),
                    ("q", 200),
                    ("before", 40),
                    ("beforeId", 64),
                    ("limit", 4),
                ],
            )?;
            if q.get("status")
                .is_some_and(|s| !STATUSES.contains(&s.as_str()))
            {
                return invalid();
            }
            let repo = Repo::of(&state, &p)?;
            let mut before = None;
            if let (Some(b), Some(id)) = (
                q.get("before").filter(|s| !s.is_empty()),
                q.get("beforeId").filter(|s| !s.is_empty()),
            ) {
                let Some(iso) = js::date::parse(b).and_then(js::date::iso_string) else {
                    return Ok(status(StatusCode::BAD_REQUEST, "before is not a date"));
                };
                before = Some((iso, id.clone()));
            }
            #[allow(clippy::cast_possible_truncation)]
            let limit = q.get("limit").filter(|l| !l.is_empty()).map_or(50, |l| {
                js::parse_int(l)
                    .filter(|n| *n != 0.0)
                    .map_or(50, |n| n as i64)
            });
            let filter = MailListFilter {
                account_id: q.get("account").cloned(),
                status: q.get("status").cloned(),
                unread: q.get("unread").is_some_and(|u| u == "true"),
                q: q.get("q").cloned(),
                limit,
                max_level: None,
                before,
            };
            let rows = repo
                .mail()
                .await?
                .host()
                .list(&repo.ctx(), filter)
                .await
                .map_err(Failure::internal)?;
            Ok(Reply::ok(json!(
                rows.iter().map(summary).collect::<Vec<_>>()
            )))
        }
        .await,
    )
}

/// `GET /api/mail/messages/{id}`.
pub(crate) async fn message(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Handled {
    done(
        async {
            id_ok(&id)?;
            let repo = Repo::of(&state, &p)?;
            let Some(m) = repo.message(&id).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Message not found"));
            };
            let kept = repo.raw_kept(&m).await?;
            Ok(Reply::ok(view(&m, kept)))
        }
        .await,
    )
}

/// `PATCH /api/mail/messages/{id}` `{ unread }`.
pub(crate) async fn set_unread(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Handled {
    done(
        async {
            id_ok(&id)?;
            let b = body(&bytes)?;
            let Some(unread) = b.get("unread").and_then(Value::as_bool) else {
                return invalid();
            };
            let repo = Repo::of(&state, &p)?;
            match repo.set_unread(&id, unread).await? {
                Some(m) => Ok(Reply::ok(summary(&m))),
                None => Ok(status(StatusCode::NOT_FOUND, "Message not found")),
            }
        }
        .await,
    )
}

/// `downloadType`: what a browser could run as a page goes as plain bytes.
fn download_type(content_type: &str) -> String {
    let t = content_type.to_lowercase();
    let t = js::trim(t.split(';').next().unwrap_or_default()).to_owned();
    let runnable = [
        "text/html",
        "application/xhtml",
        "image/svg",
        "text/xml",
        "application/xml",
        "text/javascript",
        "application/javascript",
    ]
    .iter()
    .any(|p| t.starts_with(p));
    let token = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
    };
    let shaped = t.split_once('/').is_some_and(|(a, b)| token(a) && token(b));
    if runnable || !shaped {
        "application/octet-stream".into()
    } else {
        t
    }
}

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `GET /api/mail/messages/{id}/attachments/{index}`: always a download.
pub(crate) async fn attachment(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, index)): Path<(String, String)>,
) -> Response {
    let not_found = || status(StatusCode::NOT_FOUND, "Attachment not found").into_response();
    let out: Out<Response> = async {
        id_ok(&id)?;
        if !(1..=4).contains(&index.len()) || !index.bytes().all(|b| b.is_ascii_digit()) {
            return invalid();
        }
        let repo = Repo::of(&state, &p)?;
        let Some(raw) = repo.raw(&id).await? else {
            return Ok(not_found());
        };
        let n: usize = index.parse().unwrap_or(usize::MAX);
        let Some(a) =
            tokio::task::spawn_blocking(move || parse::attachments_of(&raw).into_iter().nth(n))
                .await
                .map_err(|e| Failure::internal(e.to_string()))?
        else {
            return Ok(not_found());
        };
        let encoded = encode_uri_component(&a.filename);
        let res = Response::builder()
            .header(header::CONTENT_TYPE, download_type(&a.content_type))
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{encoded}\"; filename*=UTF-8''{encoded}"),
            )
            .header("x-content-type-options", "nosniff")
            .header(header::CACHE_CONTROL, "private, max-age=60")
            .body(Body::from(a.content))
            .map_err(|e| Failure::internal(e.to_string()))?;
        Ok(res)
    }
    .await;
    match out {
        Ok(r) => r,
        Err(Refusal::Reply(r)) => r.into_response(),
        Err(e) => match done(Err(e)) {
            Ok(r) => r.into_response(),
            Err(f) => f.into_response(),
        },
    }
}

fn send_err(e: SendError) -> MailErr {
    match e {
        SendError::Mail(m) => {
            let code = match m.as_str() {
                "Draft not found" | "This message is not a draft" | "Mail account not found" => {
                    "not_found"
                }
                "This mail account has no outgoing server"
                | "The draft has no recipient"
                | "The draft changed or is already being sent. Reload it before trying again."
                | "The draft changed after review. Reload it and review the new content before sending." => {
                    "invalid"
                }
                m if m.starts_with("A message can have at most ") => "invalid",
                _ => "failed",
            };
            MailErr::Send(code, m)
        }
        SendError::Other(m) => MailErr::Other(m),
    }
}

fn recipients(v: Option<&Value>) -> Result<Vec<octipus_tools::mail::MailAddress>, MailErr> {
    parse_recipients(Some(v.unwrap_or(&json!([])))).map_err(MailErr::Input)
}

async fn create_draft_inner(
    repo: &Repo<'_>,
    b: &Obj,
) -> Result<Option<(StatusCode, Value)>, MailErr> {
    let mail = repo.mail().await?;
    let ctx = repo.ctx();
    let host = mail.host();
    let not_found = |what: &str| {
        Ok(Some((
            StatusCode::NOT_FOUND,
            json!({ "error": format!("{what} not found") }),
        )))
    };
    if let Some(reply_to) = b
        .get("replyTo")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let original = host.message(&ctx, reply_to).await.map_err(MailErr::Other)?;
        let Some(original) = original.filter(|o| o.status == "received") else {
            return not_found("Message");
        };
        let Some(account) = host
            .account(&ctx, &original.account_id)
            .await
            .map_err(MailErr::Other)?
        else {
            return not_found("Mail account");
        };
        let text = b.get("body").and_then(Value::as_str).unwrap_or_default();
        let all = b.get("all").and_then(Value::as_bool) == Some(true);
        let write = reply_draft(&account, &original, text, all).map_err(MailErr::Input)?;
        repo.can("write")?;
        // `replyProtectionLevel`: never below the original's (unclear counts as 4).
        let level = account.default_protection_level.map(|d| {
            d.max(
                original
                    .protection_level
                    .filter(|l| (1..=4).contains(l))
                    .unwrap_or(4),
            )
        });
        let draft = host
            .insert_draft(&ctx, &account, write, Some(level), None)
            .await
            .map_err(MailErr::Other)?;
        return Ok(Some((StatusCode::CREATED, view(&draft, false))));
    }
    let account = match b
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(id) => host.account(&ctx, id).await.map_err(MailErr::Other)?,
        None => None,
    };
    let Some(account) = account else {
        return not_found("Mail account");
    };
    let write = MailDraftWrite {
        to_addresses: recipients(b.get("to"))?,
        cc_addresses: recipients(b.get("cc"))?,
        subject: clean_subject(b.get("subject")),
        body_text: clean_body(b.get("body")),
        in_reply_to: None,
        references: None,
    };
    repo.can("write")?;
    let draft = host
        .insert_draft(&ctx, &account, write, None, None)
        .await
        .map_err(MailErr::Other)?;
    Ok(Some((StatusCode::CREATED, view(&draft, false))))
}

fn draft_body_ok(b: &Obj, create: bool) -> bool {
    recipients_ok(b.get("to"))
        && recipients_ok(b.get("cc"))
        && str_max(b.get("subject"), 500).is_ok()
        && str_max(b.get("body"), 100_000).is_ok()
        && (!create
            || (str_max(b.get("accountId"), 64).is_ok()
                && str_max(b.get("replyTo"), 64).is_ok()
                && b.get("all").is_none_or(Value::is_boolean)))
}

/// `POST /api/mail/drafts`: a new draft, or with `replyTo` a reply.
pub(crate) async fn create_draft(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Handled {
    done(
        async {
            let b = body(&bytes)?;
            if !draft_body_ok(&b, true) {
                return invalid();
            }
            let repo = Repo::of(&state, &p)?;
            match create_draft_inner(&repo, &b).await {
                Ok(Some((s, v))) => Ok(Reply::status(s, v)),
                Ok(None) => Ok(status(StatusCode::NOT_FOUND, "Mail account not found")),
                Err(e) => refused(e),
            }
        }
        .await,
    )
}

/// `PATCH /api/mail/drafts/{id}`.
pub(crate) async fn update_draft(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Handled {
    done(
        async {
            id_ok(&id)?;
            let b = body(&bytes)?;
            if !draft_body_ok(&b, false) {
                return invalid();
            }
            let repo = Repo::of(&state, &p)?;
            let out = async {
                let patch = DraftPatch {
                    to_addresses: b.get("to").map(|v| recipients(Some(v))).transpose()?,
                    cc_addresses: b.get("cc").map(|v| recipients(Some(v))).transpose()?,
                    subject: b.get("subject").map(|v| clean_subject(Some(v))),
                    body_text: b.get("body").map(|v| clean_body(Some(v))),
                };
                repo.can("write")?;
                let mail = repo.mail().await?;
                mail.host()
                    .update_draft(&repo.ctx(), &id, patch)
                    .await
                    .map_err(MailErr::Other)
            }
            .await;
            match out {
                Ok(Some(m)) => Ok(Reply::ok(view(&m, false))),
                Ok(None) => Ok(status(StatusCode::NOT_FOUND, "Draft not found")),
                Err(e) => refused(e),
            }
        }
        .await,
    )
}

/// `DELETE /api/mail/drafts/{id}`.
pub(crate) async fn delete_draft(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Handled {
    done(async {
        id_ok(&id)?;
        let repo = Repo::of(&state, &p)?;
        repo.can("write")?;
        let deleted = if is_uuid(&id) {
            let sql = format!(
                "DELETE FROM mail_messages m WHERE m.id = $3::uuid AND m.status IN ('draft', 'failed') AND {}
                 RETURNING m.id::text",
                repo.rows("m")
            );
            sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
                .bind(&repo.user)
                .bind(repo.ws.as_deref())
                .bind(&id)
                .fetch_optional(repo.db)
                .await?
                .is_some()
        } else {
            false
        };
        Ok(if deleted {
            Reply::ok(json!({ "deleted": true }))
        } else {
            status(StatusCode::NOT_FOUND, "Draft not found")
        })
    }
    .await)
}

/// `POST /api/mail/drafts/{id}/send` `{ confirm: true, expectedRevision? }`.
pub(crate) async fn send_draft(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Handled {
    done(async {
        id_ok(&id)?;
        let b = body(&bytes)?;
        let Some(confirm) = b.get("confirm").and_then(Value::as_bool) else {
            return invalid();
        };
        let expected = match b.get("expectedRevision") {
            None => None,
            Some(Value::String(r))
                if r.len() == 64 && r.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                Some(r.clone())
            }
            Some(_) => return invalid(),
        };
        let repo = Repo::of(&state, &p)?;
        if !confirm {
            return Ok(status(StatusCode::BAD_REQUEST, "Sending needs confirm: true"));
        }
        let out = async {
            let mail = repo.mail().await?;
            let ctx = repo.ctx();
            let reviewed = if let Some(expected) = expected {
                let draft = mail.host().message(&ctx, &id).await.map_err(MailErr::Other)?;
                match draft {
                    None => return Err(MailErr::Send("not_found", "Draft not found".into())),
                    Some(d) if d.status != "draft" && d.status != "failed" => {
                        return Err(MailErr::Send("not_found", "This message is not a draft".into()));
                    }
                    Some(d) if revision(&d) != expected => {
                        return Err(MailErr::Send(
                            "invalid",
                            "The draft changed after review. Reload it and review the new content before sending.".into(),
                        ));
                    }
                    Some(d) => Some(d),
                }
            } else {
                None
            };
            repo.can("write")?;
            mail.send_draft(&ctx, &id, reviewed.as_ref()).await.map_err(send_err)?;
            let row = mail.host().message(&ctx, &id).await.map_err(MailErr::Other)?;
            Ok(row.map_or_else(|| json!({ "id": id, "status": "sent" }), |m| view(&m, false)))
        }
        .await;
        match out {
            Ok(v) => Ok(Reply::ok(v)),
            Err(e) => refused(e),
        }
    }
    .await)
}

// ── /api/mail/client (imap-mailbox.ts) ──────────────────────────────────

fn address(a: Option<&octipus_tools::mail::MailAddress>) -> Value {
    let mut o = Map::new();
    if let Some(Some(n)) = a
        .and_then(|a| a.name.as_ref())
        .filter(|n| n.as_ref().is_some_and(|n| !n.is_empty()))
    {
        o.insert("name".into(), json!(n));
    }
    o.insert("email".into(), json!(a.map_or("", |a| a.address.as_str())));
    Value::Object(o)
}

/// `imapItem(messageSummary(m))`.
pub(crate) fn imap_item(m: &MailMessage) -> Value {
    json!({
        "id": m.id, "provider": "imap", "mailbox": format!("imap:{}", m.account_id), "status": m.status,
        "from": address(m.from_address.as_ref()),
        "to": m.to_addresses.iter().map(|a| address(Some(a))).collect::<Vec<_>>(),
        "subject": m.subject, "snippet": m.snippet, "receivedAt": m.date, "unread": m.unread,
        "hasAttachments": !m.attachments.is_empty(),
    })
}

/// `imapMessage(messageView(m, rawKept))`.
fn imap_message(m: &MailMessage, raw_kept: bool) -> Value {
    let Value::Object(mut o) = imap_item(m) else {
        return Value::Null;
    };
    o.insert(
        "cc".into(),
        json!(
            m.cc_addresses
                .iter()
                .map(|a| address(Some(a)))
                .collect::<Vec<_>>()
        ),
    );
    o.insert("body".into(), json!(m.body_text));
    if let Some(h) = m.body_html.as_deref().filter(|h| !h.is_empty()) {
        o.insert("html".into(), json!(h));
    }
    let attachments: Vec<Value> = if raw_kept {
        m.attachments
            .iter()
            .enumerate()
            .map(|(i, a)| json!({ "id": i.to_string(), "name": a.filename, "size": a.size, "contentType": a.content_type }))
            .collect()
    } else {
        vec![]
    };
    o.insert("attachments".into(), json!(attachments));
    o.insert("revision".into(), json!(revision(m)));
    o.insert("sendError".into(), json!(m.error));
    Value::Object(o)
}

/// `parseImapPageToken`.
fn page_token(token: &str) -> Option<(String, String)> {
    let mut parts = token.split('~');
    let (iso, id) = (parts.next()?, parts.next()?);
    if parts.next().is_some() || !is_uuid(id) {
        return None;
    }
    let iso = js::date::parse(iso).and_then(js::date::iso_string)?;
    Some((iso, id.to_owned()))
}

/// `storedTriage(userId, imap:<account>, ids)`.
async fn stored_triage(
    db: &PgPool,
    user: &str,
    mailbox: &str,
    ids: &[String],
) -> Result<Map<String, Value>, Failure> {
    type Label = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Label> = sqlx::query_as(
        "SELECT message_id, label_source, label_priority, label_category, triage::text FROM email_triage_labels
         WHERE user_id = $1::uuid AND provider = $2 AND message_id = ANY($3)",
    )
    .bind(user)
    .bind(mailbox)
    .bind(ids)
    .fetch_all(db)
    .await?;
    let mut out = Map::new();
    for (id, source, priority, category, triage) in rows {
        if source.as_deref() == Some("user")
            && let Some(p) = priority.filter(|p| !p.is_empty())
        {
            let mut t = json!({ "priority": p });
            if let Some(c) = category.filter(|c| !c.is_empty()) {
                t["category"] = json!(c);
            }
            t["source"] = json!("owner");
            out.insert(id, t);
        } else if let Some(t) = triage
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(Value::is_object)
        {
            let mut o = json!({ "priority": t["priority"] });
            for k in ["category", "reason"] {
                if t[k].as_str().is_some_and(|s| !s.is_empty()) {
                    o[k] = t[k].clone();
                }
            }
            o["source"] = t["source"].clone();
            out.insert(id, o);
        }
    }
    Ok(out)
}

/// `GET /api/mail/client/messages`: `listImap`.
pub(crate) async fn client_list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Handled {
    done(
        async {
            let q = query(
                raw.as_deref(),
                &[
                    ("account", 64),
                    ("q", 200),
                    ("unread", 5),
                    ("limit", 3),
                    ("pageToken", 120),
                ],
            )?;
            let Some(account) = q.get("account").cloned() else {
                return invalid();
            };
            let folder = q.get("folder").map_or("inbox", String::as_str);
            let Some(&(_, folder_status)) = IMAP_FOLDERS.iter().find(|f| f.0 == folder) else {
                return invalid();
            };
            let repo = Repo::of(&state, &p)?;
            let mail = repo.mail().await?;
            let ctx = repo.ctx();
            let found = if is_uuid(&account) {
                mail.host()
                    .account(&ctx, &account)
                    .await
                    .map_err(Failure::internal)?
            } else {
                None
            };
            if found.is_none() {
                return Ok(status(StatusCode::NOT_FOUND, "Mail account not found"));
            }
            let token = q.get("pageToken").filter(|t| !t.is_empty());
            let before = token.and_then(|t| page_token(t));
            if token.is_some() && before.is_none() {
                return Ok(status(StatusCode::BAD_REQUEST, "Invalid page token"));
            }
            #[allow(clippy::cast_possible_truncation)]
            let limit = js::parse_int(q.get("limit").map_or("25", String::as_str))
                .filter(|n| *n != 0.0)
                .map_or(25, |n| n as i64)
                .clamp(1, 50);
            let search = q
                .get("q")
                .map(|s| js::trim(s).to_owned())
                .filter(|s| !s.is_empty());
            let first = folder == "inbox" && before.is_none() && search.is_none();
            let rows = mail
                .host()
                .list(
                    &ctx,
                    MailListFilter {
                        account_id: Some(account.clone()),
                        status: Some(folder_status.into()),
                        unread: q.get("unread").is_some_and(|u| u == "true"),
                        q: search,
                        limit,
                        max_level: None,
                        before: before.clone(),
                    },
                )
                .await
                .map_err(Failure::internal)?;
            let mailbox = format!("imap:{account}");
            let triage = if folder == "inbox" && !rows.is_empty() {
                let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
                stored_triage(repo.db, &repo.user, &mailbox, &ids)
                    .await
                    .unwrap_or_default()
            } else {
                Map::new()
            };
            let items: Vec<Value> = rows
                .iter()
                .map(|r| {
                    let mut item = imap_item(r);
                    if let Some(t) = triage.get(&r.id) {
                        item["triage"] = t.clone();
                    }
                    item
                })
                .collect();
            let mut out = json!({ "provider": null, "mailbox": mailbox, "items": items });
            if i64::try_from(rows.len()).ok() == Some(limit)
                && let Some(last) = rows.last()
            {
                out["nextPageToken"] = json!(format!("{}~{}", last.date, last.id));
            }
            if first {
                out["unreadCount"] = json!(repo.unread_count(&account).await.unwrap_or(0));
            }
            Ok(Reply::ok(out))
        }
        .await,
    )
}

/// `GET /api/mail/client/messages/{id}`: `readImap`.
pub(crate) async fn client_read(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Handled {
    done(
        async {
            id_ok(&id)?;
            let repo = Repo::of(&state, &p)?;
            let Some(m) = repo.message(&id).await? else {
                return Ok(status(StatusCode::NOT_FOUND, "Message not found"));
            };
            let kept = repo.raw_kept(&m).await?;
            Ok(Reply::ok(imap_message(&m, kept)))
        }
        .await,
    )
}

/// `POST /api/mail/client/messages/batch`: `markImap`.
pub(crate) async fn client_batch(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Handled {
    done(
        async {
            let b = body(&bytes)?;
            let ids: Option<Vec<String>> = b.get("ids").and_then(Value::as_array).and_then(|a| {
                (1..=100).contains(&a.len()).then_some(())?;
                a.iter()
                    .map(|v| {
                        v.as_str()
                            .filter(|s| js::utf16_len(s) <= 64)
                            .map(str::to_owned)
                    })
                    .collect()
            });
            let action = b.get("action").and_then(Value::as_str);
            let (Some(ids), Some(action @ ("read" | "unread"))) = (ids, action) else {
                return invalid();
            };
            let repo = Repo::of(&state, &p)?;
            let (mut marked, mut failed) = (vec![], vec![]);
            for id in ids {
                match repo.set_unread(&id, action == "unread").await {
                    Ok(Some(_)) => marked.push(id),
                    // A role refusal is the caller's, not one message's.
                    Err(r @ Refusal::Space(..)) => return Err(r),
                    Ok(None) | Err(_) => failed.push(id),
                }
            }
            Ok(Reply::ok(json!({ "done": marked, "failed": failed })))
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_match_node() {
        assert_eq!(
            display_name(Some(" A\r\n\"B\" <c> ")),
            Some("A B   c".into())
        );
        assert_eq!(display_name(Some("  ")), None);
        assert_eq!(
            download_type("TEXT/HTML; charset=x"),
            "application/octet-stream"
        );
        assert_eq!(download_type("application/pdf"), "application/pdf");
        assert_eq!(download_type("weird"), "application/octet-stream");
        assert_eq!(encode_uri_component("a b/ü.pdf"), "a%20b%2F%C3%BC.pdf");
        assert!(
            page_token("2026-12-15T10:00:00.000Z~aaaaaaaa-0000-4000-8000-000000000001").is_some()
        );
        assert!(page_token("x~y").is_none());
        let pw = passwords_of(
            json!({ "passwords": { "incoming": "", "outgoing": null } })
                .as_object()
                .unwrap(),
        );
        assert_eq!(pw, [None, Some(None)]);
    }
}
