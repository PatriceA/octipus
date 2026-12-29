//! The inbound email channel (src/channels/email/index.ts, inbox.ts,
//! store.ts; docs/CHANNELS.md#email): mail to a dedicated IMAP mailbox
//! becomes a conversation, and the answer is a reply threaded under the mail
//! it answers, saved as a draft (`emailChannel.replyMode: draft`, the
//! default) or sent at once (`send`).
//!
//! No second mail stack: the mailbox is an ordinary mail account owned by an
//! active admin, read and written through that admin's personal scope
//! (octipus-tools' [`PgMail`]); new mail comes in through the mail sync
//! ([`sync_account`]), answers are drafts of that account, sent by
//! [`Mail::send_draft_with`]. The mailbox is the channel's alone: automatic
//! triage, the mail tool and the plugin host skip `emailChannel.accountId`.
//!
//! Durable queue: one `email_channel_messages` row per received mail,
//! claimed (`processing`) before it is looked at, so no mail is handled
//! twice, by this process or another, and mail not looked at yet survives a
//! restart (the next check reads it). A claim a dead process left behind is
//! recorded as dropped (`error`) after [`STALE_CLAIM_MS`], never answered
//! late.
//!
//! Entry points for the coordinator: [`start`] (boot: open, register,
//! poll every `pollSeconds`) and [`tick`] (one scheduled pass: follow a
//! settings change, then check).

mod content;
mod headers;
#[cfg(test)]
mod tests_pg;

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mail_parser::{Address, MessageParser};
use octipus_models::js;
use octipus_security::crypto::sha256_hex;
use octipus_tools::ToolContext;
use octipus_tools::mail::{
    Mail, MailAccount, MailAddress, MailDraftWrite, MailHost as _, MailMessage, PgMail, SendError,
};
use serde_json::Value;
use sqlx::PgPool;

use self::content::{FORWARD_SUBJECT, MAX_REFERENCES, REPLY_PREFIX, mail_content};
use self::headers::{
    authentication_verdict, domain_of, first, header_lines, loop_reason, message_ids,
    plain_from_address,
};
use super::inbound::{self, Inbound};
use super::registry::{self, Channel, Outbound};
use crate::AppState;
use crate::routes::mail::sync::{SYNC_ACCOUNT_JSON, SyncAccount, sync_account};
use crate::routes::mail::tool_mail;

/// `LOOKBACK_MS`: mail older than this when reached is recorded, not answered.
pub(crate) const LOOKBACK_MS: i64 = 2 * 60 * 60_000;
const UNSEEN_WINDOW_MS: i64 = 7 * 24 * 60 * 60_000;
const BATCH: i64 = 50;
const MAX_PER_CHECK: usize = 1000;
const DROPPED_KEPT_MS: i64 = 30 * 24 * 60 * 60_000;
const RECORDS_KEPT_MS: i64 = 90 * 24 * 60 * 60_000;
const UNLINKED_SCRUB_MS: i64 = 24 * 60 * 60_000;
const HOUR_MS: i64 = 60 * 60_000;
/// A `processing` claim older than this belongs to a process that died.
pub(crate) const STALE_CLAIM_MS: i64 = 15 * 60_000;
const IGNORED_KEPT: usize = 1000;
/// `REPLY_HEADERS` (RFC 3834): other robots do not answer the channel's answers.
pub(crate) const REPLY_HEADERS: [(&str, &str); 2] = [
    ("Auto-Submitted", "auto-replied"),
    ("X-Auto-Response-Suppress", "All"),
];

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `'epoch' + ms`: a JS time as a Postgres bind.
const AT: &str = "('epoch'::timestamptz + {} * interval '1 millisecond')";
fn at(n: u8) -> String {
    AT.replace("{}", &format!("${n}"))
}

// ── Settings ──────────────────────────────────────────────────────

/// `EmailChannelConfig`, defaults as the zod schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) enabled: bool,
    /// `send`, else drafts.
    pub(crate) send: bool,
    pub(crate) account_id: String,
    pub(crate) allowed_senders: Vec<String>,
    pub(crate) trusted_authserv_ids: Vec<String>,
    pub(crate) poll_seconds: u64,
    pub(crate) max_message_bytes: i64,
    pub(crate) max_per_sender_per_hour: i64,
}

impl Config {
    /// From the settings service's `emailChannel.*` keys.
    pub(crate) fn from_service(get: impl Fn(&str) -> Option<Value>) -> Self {
        let key = |k: &str| get(&format!("emailChannel.{k}"));
        let int = |k: &str, lo: i64, hi: i64, d: i64| {
            key(k)
                .and_then(|v| v.as_f64())
                .filter(|f| f.fract() == 0.0)
                .map_or(d, |f| {
                    #[allow(clippy::cast_possible_truncation)] // clamped
                    let n = f.clamp(-9e15, 9e15) as i64;
                    if (lo..=hi).contains(&n) { n } else { d }
                })
        };
        let list = |k: &str| -> Vec<String> {
            match key(k) {
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                Some(Value::String(s)) => s
                    .split(',')
                    .map(|s| js::trim(s).to_owned())
                    .filter(|s| !s.is_empty())
                    .collect(),
                _ => vec![],
            }
        };
        Self {
            enabled: key("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
            send: key("replyMode")
                .and_then(|v| v.as_str().map(str::to_owned))
                .as_deref()
                == Some("send"),
            account_id: key("accountId")
                .and_then(|v| v.as_str().map(|s| js::trim(s).to_owned()))
                .unwrap_or_default(),
            allowed_senders: list("allowedSenders"),
            trusted_authserv_ids: list("trustedAuthservIds"),
            poll_seconds: u64::try_from(int("pollSeconds", 15, 3600, 60)).unwrap_or(60),
            max_message_bytes: int("maxMessageBytes", 1024, 25 * 1024 * 1024, 10 * 1024 * 1024),
            max_per_sender_per_hour: int("maxPerSenderPerHour", 1, 1000, 20),
        }
    }

    /// The live config, when the channel may run (`isEnabled` plus the
    /// channels and mail modules, `OCTIPUS_CHANNELS` and the policy file).
    async fn live(state: &AppState) -> Option<Self> {
        let native = state.native.as_ref()?;
        let external = super::external_enabled(state.env());
        let modules = crate::routes::tool_registry::enabled_modules(native).await;
        let settings = native.settings().current().await?;
        let cfg = Self::from_service(|k| settings.service.get(k).cloned());
        (external
            && cfg.enabled
            && !cfg.account_id.is_empty()
            && modules.contains("mail")
            && modules.contains("channels"))
        .then_some(cfg)
    }
}

// ── The channel's records (store.ts) ─────────────────────────────

/// `InboundRecord`: what a reply to an inbound mail needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboundRecord {
    pub(crate) id: String,
    pub(crate) address: String,
    pub(crate) user_id: Option<String>,
    pub(crate) message_id_header: String,
    pub(crate) thread_key: String,
    pub(crate) subject: String,
    pub(crate) references: Option<String>,
}

/// `InboundPatch`.
#[derive(Default)]
struct Patch<'a> {
    status: &'a str,
    reason: Option<&'a str>,
    address: Option<&'a str>,
    user_id: Option<&'a str>,
    message_id_header: Option<&'a str>,
    thread_key: Option<&'a str>,
    subject: Option<&'a str>,
    references: Option<&'a str>,
}

/// `id, address, user_id, message_id_header, thread_key, subject, references`.
type RecordRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// `email_channel_messages` (src/channels/email/store.ts).
struct Store<'a>(&'a PgPool);

impl Store<'_> {
    async fn claim(&self, account: &str, mail: &str) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO email_channel_messages (account_id, mail_message_id, direction, status)
             VALUES ($1::uuid, $2::uuid, 'in', 'processing') ON CONFLICT DO NOTHING RETURNING id::text",
        )
        .bind(account)
        .bind(mail)
        .fetch_optional(self.0)
        .await
    }

    async fn finish(&self, id: &str, p: &Patch<'_>) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE email_channel_messages SET status = $2, reason = $3, address = $4, user_id = $5::uuid,
               message_id_header = $6, thread_key = $7, subject = $8, \"references\" = $9
             WHERE id = $1::uuid",
        )
        .bind(id)
        .bind(p.status)
        .bind(p.reason)
        .bind(p.address)
        .bind(p.user_id)
        .bind(p.message_id_header)
        .bind(p.thread_key)
        .bind(p.subject)
        .bind(p.references)
        .execute(self.0)
        .await
        .map(drop)
    }

    async fn seen(&self, account: &str, header: &str, except: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM email_channel_messages WHERE account_id = $1::uuid
               AND message_id_header = $2 AND id <> $3::uuid)",
        )
        .bind(account)
        .bind(header)
        .bind(except)
        .fetch_one(self.0)
        .await
    }

    async fn thread_of(
        &self,
        account: &str,
        user: &str,
        ids: &[String],
    ) -> Result<Option<String>, sqlx::Error> {
        if ids.is_empty() {
            return Ok(None);
        }
        sqlx::query_scalar(
            "SELECT thread_key FROM email_channel_messages WHERE account_id = $1::uuid AND user_id = $2::uuid
               AND message_id_header = ANY($3) AND thread_key IS NOT NULL ORDER BY created_at DESC LIMIT 1",
        )
        .bind(account)
        .bind(user)
        .bind(ids)
        .fetch_optional(self.0)
        .await
    }

    async fn answered_since(
        &self,
        account: &str,
        address: &str,
        since: i64,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM email_channel_messages WHERE account_id = $1::uuid AND direction = 'in'
               AND address = $2 AND status IN ('accepted', 'answered') AND created_at >= {}",
            at(3)
        )))
        .bind(account)
        .bind(address)
        .bind(since)
        .fetch_one(self.0)
        .await
    }

    /// `replyTarget`: record `id` of the thread, or its newest accepted mail.
    async fn reply_target(
        &self,
        account: &str,
        thread: &str,
        id: Option<&str>,
    ) -> Result<Option<InboundRecord>, sqlx::Error> {
        let id = id.filter(|id| crate::pipeline::workspace::is_uuid(id));
        let row: Option<RecordRow> =
            sqlx::query_as(
                "SELECT id::text, address, user_id::text, message_id_header, thread_key, subject, \"references\"
                   FROM email_channel_messages WHERE account_id = $1::uuid AND direction = 'in'
                    AND (thread_key = $2 OR ($3::uuid IS NULL AND address = $2 AND status = 'accepted'))
                    AND status IN ('accepted', 'answered')
                    AND ($3::uuid IS NULL OR id = $3::uuid)
                  ORDER BY created_at DESC LIMIT 1",
            )
            .bind(account)
            .bind(thread)
            .bind(id)
            .fetch_optional(self.0)
            .await?;
        Ok(row.and_then(
            |(id, address, user_id, header, thread_key, subject, references)| {
                Some(InboundRecord {
                    id,
                    address: address?,
                    user_id,
                    message_id_header: header?,
                    thread_key: thread_key?,
                    subject: subject.unwrap_or_default(),
                    references,
                })
            },
        ))
    }

    async fn record_outbound(
        &self,
        account: &str,
        to: &InboundRecord,
        mail: Option<&str>,
        header: Option<&str>,
        status: &str,
        reason: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO email_channel_messages (account_id, mail_message_id, direction, status, reason,
               address, user_id, message_id_header, thread_key)
             VALUES ($1::uuid, $2::uuid, 'out', $3, $4, $5, $6::uuid, $7, $8)",
        )
        .bind(account)
        .bind(mail)
        .bind(status)
        .bind(reason)
        .bind(&to.address)
        .bind(to.user_id.as_deref())
        .bind(header)
        .bind(&to.thread_key)
        .execute(self.0)
        .await?;
        Ok(())
    }

    /// `prune`: retention, and scrubbing records of unlinked senders.
    async fn prune(&self, account: &str, now: i64) -> Result<(), sqlx::Error> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM email_channel_messages WHERE account_id = $1::uuid
               AND ((status = 'dropped' AND created_at < {}) OR created_at < {})",
            at(2),
            at(3)
        )))
        .bind(account)
        .bind(now - DROPPED_KEPT_MS)
        .bind(now - RECORDS_KEPT_MS)
        .execute(self.0)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE email_channel_messages SET address = NULL, subject = NULL, \"references\" = NULL
              WHERE account_id = $1::uuid AND user_id IS NULL AND status <> 'dropped'
                AND created_at < {} AND address IS NOT NULL",
            at(2)
        )))
        .bind(account)
        .bind(now - UNLINKED_SCRUB_MS)
        .execute(self.0)
        .await?;
        Ok(())
    }

    /// Resume after a crash: a claim left `processing` is recorded as
    /// dropped (`error`), as a failure part way is.
    async fn release_stale(&self, account: &str, now: i64) -> Result<u64, sqlx::Error> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE email_channel_messages SET status = 'dropped', reason = 'error'
              WHERE account_id = $1::uuid AND direction = 'in' AND status = 'processing' AND created_at < {}",
            at(2)
        )))
        .bind(account)
        .bind(now - STALE_CLAIM_MS)
        .execute(self.0)
        .await
        .map(|r| r.rows_affected())
    }
}

// ── The mailbox (adminMailbox) ───────────────────────────────────

/// A received mail not looked at yet.
#[derive(Debug, Clone)]
pub(crate) struct Unseen {
    pub(crate) id: String,
    pub(crate) size: i64,
    /// `mail_messages.date`, epoch ms.
    pub(crate) date: i64,
}

/// The channel's mailbox, read and written as its admin owner.
pub(crate) struct Mailbox {
    pub(crate) account: MailAccount,
    owner: String,
    mail: Mail<PgMail>,
}

impl Mailbox {
    fn ctx(&self) -> ToolContext {
        ToolContext {
            user_id: self.owner.clone(),
            ..ToolContext::default()
        }
    }

    /// `adminMailbox(accountId)`: the account, when it is a personal mailbox
    /// of an active admin; any other user's mailbox is never reached.
    pub(crate) async fn of_admin(
        state: &AppState,
        db: &PgPool,
        id: &str,
    ) -> Result<Option<Self>, String> {
        if !crate::pipeline::workspace::is_uuid(id) {
            return Ok(None);
        }
        let owner: Option<String> = sqlx::query_scalar(
            "SELECT a.user_id::text FROM mail_accounts a JOIN users u ON u.id = a.user_id
              WHERE a.id = $1::uuid AND u.is_admin AND u.is_active",
        )
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
        let Some(owner) = owner else { return Ok(None) };
        let mail = tool_mail(state, db).await.map_err(|e| format!("{e:?}"))?;
        let ctx = ToolContext {
            user_id: owner.clone(),
            ..ToolContext::default()
        };
        // The admin's personal scope: their own mailboxes, never a space's.
        let Some(account) = mail.host().account(&ctx, id).await? else {
            return Ok(None);
        };
        Ok(Some(Self {
            account,
            owner,
            mail,
        }))
    }

    /// `MailRepo.channelUnseen`: oldest first, stored since `since`.
    async fn unseen(
        &self,
        db: &PgPool,
        since: i64,
        limit: i64,
    ) -> Result<Vec<Unseen>, sqlx::Error> {
        let rows: Vec<(String, i32, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT m.id::text, m.size, (extract(epoch FROM m.date) * 1000)::int8 FROM mail_messages m
               LEFT JOIN email_channel_messages e ON e.mail_message_id = m.id
              WHERE m.account_id = $1::uuid AND m.status = 'received' AND m.created_at >= {}
                AND e.id IS NULL AND m.user_id = $3::uuid
                AND (m.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw
                      WHERE pw.id = m.workspace_id AND pw.kind = 'personal'))
              ORDER BY m.created_at LIMIT $4",
            at(2)
        )))
        .bind(&self.account.id)
        .bind(since)
        .bind(&self.owner)
        .bind(limit)
        .fetch_all(db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, size, date)| Unseen {
                id,
                size: i64::from(size),
                date,
            })
            .collect())
    }

    /// `MailRepo.raw`: `None` when it was too large to keep.
    async fn raw(&self, db: &PgPool, id: &str) -> Result<Option<Vec<u8>>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT r.raw FROM mail_raw r JOIN mail_messages m ON m.id = r.message_id
              WHERE m.id = $1::uuid AND m.account_id = $2::uuid AND m.user_id = $3::uuid",
        )
        .bind(id)
        .bind(&self.account.id)
        .bind(&self.owner)
        .fetch_optional(db)
        .await
    }

    /// `replyMessage`: to the sender only, `Re:`, threaded.
    fn reply(to: &InboundRecord, text: &str) -> MailDraftWrite {
        MailDraftWrite {
            to_addresses: vec![MailAddress {
                name: None,
                address: to.address.clone(),
            }],
            cc_addresses: vec![],
            subject: content::reply_subject(&to.subject),
            body_text: text.to_owned(),
            in_reply_to: Some(to.message_id_header.clone()),
            references: Some(content::reply_references(
                to.references.as_deref(),
                &to.message_id_header,
            )),
        }
    }

    async fn draft(&self, to: &InboundRecord, text: &str) -> Result<String, String> {
        let d = self
            .mail
            .host()
            .create_draft(&self.ctx(), &self.account, Self::reply(to, text), None)
            .await?;
        Ok(d.id)
    }

    async fn send(&self, to: &InboundRecord, text: &str) -> Result<(String, String), String> {
        let id = self.draft(to, text).await?;
        let header = self
            .mail
            .send_draft_with(&self.ctx(), &id, None, &REPLY_HEADERS)
            .await
            .map_err(send_error)?;
        Ok((id, header))
    }

    async fn send_unstored(&self, to: &InboundRecord, text: &str) -> Result<String, String> {
        let w = Self::reply(to, text);
        let message = MailMessage {
            id: String::new(),
            account_id: self.account.id.clone(),
            status: "draft".into(),
            from_address: None,
            to_addresses: w.to_addresses,
            cc_addresses: w.cc_addresses,
            reply_to: vec![],
            subject: w.subject,
            snippet: String::new(),
            body_text: w.body_text,
            body_html: None,
            date: String::new(),
            unread: false,
            attachments: vec![],
            protection_level: None,
            message_id_header: None,
            in_reply_to: w.in_reply_to,
            references: w.references,
            error: None,
        };
        self.mail
            .send_unstored(&self.account, &message, &REPLY_HEADERS)
            .await
            .map_err(send_error)
    }
}

fn send_error(e: SendError) -> String {
    match e {
        SendError::Mail(m) | SendError::Other(m) => m,
    }
}

/// `accountProblem`: why the account cannot serve the channel.
pub(crate) fn account_problem(account: Option<&MailAccount>) -> Option<&'static str> {
    let Some(a) = account else {
        return Some(
            "the mail account emailChannel.accountId names is not a personal mailbox of an admin",
        );
    };
    if a.protocol != "imap" {
        Some("the mail account is not IMAP")
    } else if a.outgoing.is_none() {
        Some("the mail account has no outgoing (SMTP) server")
    } else if !a.enabled {
        Some("the mail account is disabled")
    } else {
        None
    }
}

// ── The decision for one mail (inbox.ts) ─────────────────────────

/// `InboundTurn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Turn {
    pub(crate) record_id: String,
    pub(crate) in_reply_to: Option<String>,
    pub(crate) thread_key: String,
    pub(crate) user_id: String,
    pub(crate) address: String,
    pub(crate) content: String,
    pub(crate) ignored_attachments: Vec<String>,
}

/// `InboundOutcome`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Turn(Turn),
    Answered(&'static str),
    Dropped(&'static str),
    ClaimedElsewhere,
}

static BREAKS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[\r\n]+").unwrap_or_else(|e| panic!("{e}")));

/// `threadKeyFor`: per user, from the mail that started it.
pub(crate) fn thread_key_for(user: &str, message_id: &str) -> String {
    sha256_hex(format!("{user}\n{message_id}").as_bytes())[..32].to_owned()
}

/// `normalizeAddress`: trimmed, lower-cased, the domain in ASCII.
pub(crate) fn normalize_address(address: &str) -> String {
    let a = js::trim(address).to_lowercase();
    match a.rfind('@') {
        Some(at) => {
            let domain = domain_of(&a);
            if domain.is_empty() {
                a
            } else {
                format!("{}@{domain}", &a[..at])
            }
        }
        None => a,
    }
}

/// `attachmentsNotRead`.
pub(crate) fn attachments_not_read(names: &[String], count: usize) -> String {
    let listed = if names.is_empty() {
        String::new()
    } else {
        let more = if count > names.len() {
            format!(" and {} more", count - names.len())
        } else {
            String::new()
        };
        format!(": {}{more}", names.join(", "))
    };
    format!(
        "Attachments are not read by email{listed}. To have Octipus work with a file, upload it in the Octipus web app."
    )
}

/// The From addresses mailparser would read from the header block.
fn parsed_from(block: &[u8]) -> Option<(Vec<String>, String)> {
    let m = MessageParser::default().parse_headers(block)?;
    let mut out = vec![];
    match m.from() {
        Some(Address::List(list)) => out.extend(
            list.iter()
                .filter_map(|a| a.address.as_deref().map(str::to_owned)),
        ),
        Some(Address::Group(groups)) => {
            for g in groups {
                out.extend(
                    g.addresses
                        .iter()
                        .filter_map(|a| a.address.as_deref().map(str::to_owned)),
                );
            }
        }
        None => {}
    }
    Some((out, m.subject().unwrap_or_default().to_owned()))
}

// ── The adapter (index.ts) ───────────────────────────────────────

struct Open {
    cfg: Config,
    mailbox: Arc<Mailbox>,
}

/// `EmailChannel`.
pub(crate) struct EmailChannel {
    state: Weak<AppState>,
    open: Mutex<Option<Open>>,
    /// The config an `open` last failed for: not retried (nor logged) until it changes.
    failed_for: Mutex<Option<Config>>,
    connected: AtomicBool,
    running: tokio::sync::Mutex<()>,
    /// Files a mail had that were not read, by record id (named in its answer).
    ignored: Mutex<VecDeque<(String, Vec<String>)>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl EmailChannel {
    pub(crate) fn new(state: Weak<AppState>) -> Arc<Self> {
        Arc::new(Self {
            state,
            open: Mutex::new(None),
            failed_for: Mutex::new(None),
            connected: AtomicBool::new(false),
            running: tokio::sync::Mutex::new(()),
            ignored: Mutex::new(VecDeque::new()),
        })
    }

    fn state(&self) -> Result<Arc<AppState>, String> {
        self.state
            .upgrade()
            .ok_or_else(|| "the server is shutting down".into())
    }

    fn current(&self) -> Option<(Config, Arc<Mailbox>)> {
        lock(&self.open)
            .as_ref()
            .map(|o| (o.cfg.clone(), Arc::clone(&o.mailbox)))
    }

    /// `open(emailChannel)`: take the configured mailbox if it can serve.
    pub(crate) async fn open(&self, cfg: Config) -> bool {
        let Ok(state) = self.state() else {
            return false;
        };
        let Ok(db) = state.db().cloned() else {
            return false;
        };
        let mailbox = match Mailbox::of_admin(&state, &db, &cfg.account_id).await {
            Ok(m) => m,
            Err(err) => {
                tracing::error!(%err, "Email channel not started");
                None
            }
        };
        if let Some(problem) = account_problem(mailbox.as_ref().map(|m| &m.account)) {
            tracing::error!(account_id = %cfg.account_id, problem, "Email channel not started");
            *lock(&self.failed_for) = Some(cfg);
            return false;
        }
        let Some(mailbox) = mailbox else { return false };
        if cfg.trusted_authserv_ids.is_empty() {
            tracing::warn!(
                "Email channel: emailChannel.trustedAuthservIds is empty, so no mail can pass authentication and every mail is dropped"
            );
        }
        *lock(&self.failed_for) = None;
        *lock(&self.open) = Some(Open {
            cfg,
            mailbox: Arc::new(mailbox),
        });
        self.connected.store(true, Ordering::Release);
        true
    }

    fn close(&self) {
        *lock(&self.open) = None;
        self.connected.store(false, Ordering::Release);
    }

    /// `check()`: one pass, never two at once; turns are run in the background.
    pub(crate) async fn check(self: &Arc<Self>) {
        let Ok(_guard) = self.running.try_lock() else {
            return;
        };
        match self.check_once(now_ms()).await {
            Ok(turns) => {
                let Ok(state) = self.state() else { return };
                for t in turns {
                    let channel: Arc<dyn Channel> = self.clone();
                    let msg = Inbound {
                        chat: t.thread_key,
                        user: t.user_id,
                        text: t.content,
                        message_id: Some(t.record_id),
                        in_reply_to: t.in_reply_to,
                        attachments: Vec::new(),
                    };
                    tokio::spawn(inbound::route(Arc::clone(&state), channel, msg));
                }
            }
            Err(err) => tracing::error!(%err, "Email channel check failed"),
        }
    }

    /// `checkOnce`: the accepted turns, for the caller to run.
    pub(crate) async fn check_once(&self, now: i64) -> Result<Vec<Turn>, String> {
        let Some((cfg, _)) = self.current() else {
            return Ok(vec![]);
        };
        let state = self.state()?;
        let db = state.db().map_err(|e| format!("{e:?}"))?.clone();
        // Every check reads the mailbox again: one disabled, moved, given away
        // or stripped of its server since stops the channel.
        let mailbox = Mailbox::of_admin(&state, &db, &cfg.account_id).await?;
        if let Some(problem) = account_problem(mailbox.as_ref().map(|m| &m.account)) {
            tracing::error!(account_id = %cfg.account_id, problem, "Email channel stopped: its mailbox can no longer serve it");
            self.close();
            *lock(&self.failed_for) = Some(cfg);
            return Ok(vec![]);
        }
        let Some(mailbox) = mailbox.map(Arc::new) else {
            return Ok(vec![]);
        };
        if let Some(o) = lock(&self.open).as_mut() {
            o.mailbox = Arc::clone(&mailbox);
        }
        let store = Store(&db);
        let account = mailbox.account.id.clone();
        let released = store
            .release_stale(&account, now)
            .await
            .map_err(|e| e.to_string())?;
        if released > 0 {
            tracing::warn!(
                released,
                "Email channel: claims of an interrupted check recorded as dropped (error)"
            );
        }
        let last = mailbox
            .account
            .last_sync_at
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.timestamp_millis());
        let poll_ms = i64::try_from(cfg.poll_seconds).unwrap_or(60) * 1000;
        if last.is_none_or(|l| now - l >= poll_ms)
            && let Some(sync) = sync_row(&db, &account).await?
        {
            sync_account(&state, &sync, now_ms()).await;
        }
        let mut turns = vec![];
        let mut handled = 0;
        while handled < MAX_PER_CHECK {
            let batch = mailbox
                .unseen(&db, now - UNSEEN_WINDOW_MS, BATCH)
                .await
                .map_err(|e| e.to_string())?;
            if batch.is_empty() {
                break;
            }
            for mail in batch {
                handled += 1;
                match self.handle_inbound(&db, &cfg, &mailbox, &mail, now).await {
                    Err(err) => {
                        tracing::error!(%err, mail_message_id = %mail.id, "Email channel could not handle a mail; recorded as dropped (error)");
                    }
                    // Reasons and ids only: no address, subject or body is logged.
                    Ok(Outcome::Dropped(reason)) => {
                        tracing::info!(mail_message_id = %mail.id, reason, "Email channel dropped a mail");
                    }
                    Ok(Outcome::Turn(t)) => {
                        if !t.ignored_attachments.is_empty() {
                            let mut ignored = lock(&self.ignored);
                            ignored.push_back((t.record_id.clone(), t.ignored_attachments.clone()));
                            if ignored.len() > IGNORED_KEPT {
                                ignored.pop_front();
                            }
                        }
                        turns.push(t);
                    }
                    Ok(_) => {}
                }
            }
        }
        store
            .prune(&account, now)
            .await
            .map_err(|e| e.to_string())?;
        Ok(turns)
    }

    /// `handleInbound`: claim, then decide; a failure part way is recorded.
    async fn handle_inbound(
        &self,
        db: &PgPool,
        cfg: &Config,
        mailbox: &Mailbox,
        mail: &Unseen,
        now: i64,
    ) -> Result<Outcome, String> {
        let store = Store(db);
        let e = |e: sqlx::Error| e.to_string();
        let Some(record) = store
            .claim(&mailbox.account.id, &mail.id)
            .await
            .map_err(e)?
        else {
            return Ok(Outcome::ClaimedElsewhere);
        };
        match self.decide(db, cfg, mailbox, &record, mail, now).await {
            Ok(o) => Ok(o),
            Err(err) => {
                let dropped = Patch {
                    status: "dropped",
                    reason: Some("error"),
                    ..Patch::default()
                };
                store.finish(&record, &dropped).await.map_err(e)?;
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_lines)] // one decision, in Node's order
    async fn decide(
        &self,
        db: &PgPool,
        cfg: &Config,
        mailbox: &Mailbox,
        record: &str,
        mail: &Unseen,
        now: i64,
    ) -> Result<Outcome, String> {
        let store = Store(db);
        let account = mailbox.account.id.as_str();
        let e = |e: sqlx::Error| e.to_string();
        let dropped = |reason: &'static str, address: Option<String>, header: Option<String>| {
            let store = Store(db);
            async move {
                let p = Patch {
                    status: "dropped",
                    reason: Some(reason),
                    address: address.as_deref(),
                    message_id_header: header.as_deref(),
                    ..Patch::default()
                };
                store.finish(record, &p).await.map_err(|e| e.to_string())?;
                Ok::<_, String>(Outcome::Dropped(reason))
            }
        };
        if mail.date < now - LOOKBACK_MS {
            return dropped("too_old", None, None).await;
        }
        let Some(raw) = mailbox.raw(db, &mail.id).await.map_err(e)? else {
            return dropped("unreadable", None, None).await;
        };
        let Ok(lines) = header_lines(&raw) else {
            return dropped("malformed", None, None).await;
        };
        let Some((parsed, subject)) = parsed_from(headers::header_block(&raw)) else {
            return dropped("unreadable", None, None).await;
        };
        let address = plain_from_address(&lines, &parsed).map(|a| normalize_address(&a));
        let message_id = message_ids(first(&lines, "message-id")).into_iter().next();
        let from = address
            .clone()
            .or_else(|| parsed.first().cloned())
            .unwrap_or_default();
        if let Some(reason) = loop_reason(&lines, &from, &mailbox.account.address) {
            return dropped(reason, address, message_id).await;
        }
        let (Some(address), Some(message_id)) = (address.clone(), message_id.clone()) else {
            return dropped("from_header", address, message_id).await;
        };
        let (a, m) = (Some(address.clone()), Some(message_id.clone()));
        if store.seen(account, &message_id, record).await.map_err(e)? {
            return dropped("duplicate", a, m).await;
        }
        if authentication_verdict(&lines, &domain_of(&address), &cfg.trusted_authserv_ids).is_err()
        {
            return dropped("unauthenticated", a, m).await;
        }
        if !cfg
            .allowed_senders
            .iter()
            .any(|s| normalize_address(s) == address)
        {
            return dropped("not_allowed", a, m).await;
        }
        if store
            .answered_since(account, &address, now - HOUR_MS)
            .await
            .map_err(e)?
            >= cfg.max_per_sender_per_hour
        {
            return dropped("rate_limited", a, m).await;
        }
        let subject = BREAKS.replace_all(&subject, " ");
        let subject = js::trim(&subject);
        let subject = subject[..js::utf16_to_byte(subject, 500)].to_owned();
        // References oldest first, then In-Reply-To; the newest kept.
        let reply_ids = message_ids(first(&lines, "in-reply-to"));
        let mut refs: Vec<String> = vec![];
        for id in message_ids(first(&lines, "references"))
            .into_iter()
            .chain(reply_ids.iter().cloned())
        {
            if !refs.contains(&id) {
                refs.push(id);
            }
        }
        let refs = refs.split_off(refs.len().saturating_sub(MAX_REFERENCES));
        let references = (!refs.is_empty()).then(|| refs.join(" "));

        // From here the sender is authenticated and allowed: a notice is an answer, not backscatter.
        let answer = |kind: &'static str, text: String, user: Option<String>| {
            let (subject, references, address, message_id) = (
                subject.clone(),
                references.clone(),
                address.clone(),
                message_id.clone(),
            );
            async move {
                let thread_key = thread_key_for(
                    user.as_deref().unwrap_or(&format!("unlinked:{address}")),
                    &message_id,
                );
                let p = Patch {
                    status: "answered",
                    reason: Some(kind),
                    address: Some(&address),
                    user_id: user.as_deref(),
                    message_id_header: Some(&message_id),
                    thread_key: Some(&thread_key),
                    subject: Some(&subject),
                    references: references.as_deref(),
                };
                Store(db)
                    .finish(record, &p)
                    .await
                    .map_err(|e| e.to_string())?;
                let to = InboundRecord {
                    id: record.to_owned(),
                    address,
                    user_id: user,
                    message_id_header: message_id,
                    thread_key,
                    subject,
                    references,
                };
                self.reply(cfg, mailbox, &to, &text, Some(kind)).await?;
                Ok::<_, String>(Outcome::Answered(kind))
            }
        };

        let Some(user) = linked_user(db, &address).await? else {
            if subject.eq_ignore_ascii_case("link") {
                let code = inbound::link_code(db, "email", &address, Some(&address)).await?;
                return answer("link_code", format!("Your link code: {code}\n\nEnter it in Octipus under Settings → Channels within 15 minutes. After that, mail to this address reaches your Octipus."), None).await;
            }
            return answer("not_linked", "This address is not linked to an Octipus account yet. Send a mail with the subject \"link\" to this address to get a link code, then enter it in Octipus under Settings → Channels.".into(), None).await;
        };
        let size = mail.size.max(i64::try_from(raw.len()).unwrap_or(i64::MAX));
        if size > cfg.max_message_bytes {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)] // small
            let mb = ((cfg.max_message_bytes as f64 / 1024.0 / 1024.0).round() as i64).max(1);
            return answer("too_large", format!("Your mail is larger than {mb} MB, the most Octipus takes by mail, so it was not read. Send a smaller one, or upload the files in the Octipus web app."), Some(user)).await;
        }

        let content = mail_content(&raw);
        let mut text = content.text;
        // A new mail's subject is often the request; a reply's or a forward's is not.
        if !subject.is_empty()
            && !REPLY_PREFIX.is_match(&subject)
            && !FORWARD_SUBJECT.is_match(&subject)
        {
            text = if text.is_empty() {
                subject.clone()
            } else {
                format!("{subject}\n\n{text}")
            };
        }
        if js::trim(&text).is_empty() {
            if content.attachment_count == 0 {
                return dropped("empty", a, m).await;
            }
            return answer(
                "attachments_only",
                attachments_not_read(&content.attachment_names, content.attachment_count),
                Some(user),
            )
            .await;
        }
        if content.attachment_count > 0 {
            let _ = write!(
                text,
                "\n\n[The mail had {} attached file(s), which were not read: files are not processed by email.]",
                content.attachment_count
            );
        }
        let thread_key = match store.thread_of(account, &user, &refs).await.map_err(e)? {
            Some(t) => t,
            None => thread_key_for(&user, &message_id),
        };
        let p = Patch {
            status: "accepted",
            reason: None,
            address: Some(&address),
            user_id: Some(&user),
            message_id_header: Some(&message_id),
            thread_key: Some(&thread_key),
            subject: Some(&subject),
            references: references.as_deref(),
        };
        store.finish(record, &p).await.map_err(e)?;
        Ok(Outcome::Turn(Turn {
            record_id: record.to_owned(),
            in_reply_to: reply_ids.last().or_else(|| refs.last()).cloned(),
            thread_key,
            user_id: user,
            address,
            content: text,
            ignored_attachments: if content.attachment_count > 0 {
                content.attachment_names
            } else {
                vec![]
            },
        }))
    }

    /// `reply`: draft mode saves a draft; send mode sends (a link code
    /// without a copy). Every answer is recorded, a failure too.
    async fn reply(
        &self,
        cfg: &Config,
        mailbox: &Mailbox,
        to: &InboundRecord,
        text: &str,
        kind: Option<&str>,
    ) -> Result<String, String> {
        let state = self.state()?;
        let db = state.db().map_err(|e| format!("{e:?}"))?;
        let store = Store(db);
        let account = &mailbox.account.id;
        let sent = if !cfg.send {
            mailbox
                .draft(to, text)
                .await
                .map(|id| (Some(id.clone()), None, "drafted", id))
        } else if kind == Some("link_code") {
            mailbox
                .send_unstored(to, text)
                .await
                .map(|h| (None, Some(h.clone()), "sent", h))
        } else {
            mailbox
                .send(to, text)
                .await
                .map(|(id, h)| (Some(id), Some(h.clone()), "sent", h))
        };
        match sent {
            Ok((mail, header, status, out)) => {
                store
                    .record_outbound(
                        account,
                        to,
                        mail.as_deref(),
                        header.as_deref(),
                        status,
                        None,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(header.unwrap_or(out))
            }
            Err(err) => {
                let reason = &err[..js::utf16_to_byte(&err, 300)];
                if let Err(e) = store
                    .record_outbound(account, to, None, None, "failed", Some(reason))
                    .await
                {
                    tracing::warn!(%e, "Email channel: a failed answer was not recorded");
                }
                Err(err)
            }
        }
    }

    /// The scheduled poll (`setInterval(check, pollSeconds)`), until closed.
    /// Ends when the channel closes or reopens with another config.
    async fn poll(self: Arc<Self>, cfg: Config) {
        while self.state.strong_count() > 0 && self.current().is_some_and(|(c, _)| c == cfg) {
            self.check().await;
            tokio::time::sleep(Duration::from_secs(cfg.poll_seconds)).await;
        }
    }
}

/// The `SyncAccount` row of the channel's mailbox.
async fn sync_row(db: &PgPool, account: &str) -> Result<Option<SyncAccount>, String> {
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {SYNC_ACCOUNT_JSON} FROM mail_accounts a WHERE a.id = $1::uuid"
    )))
    .bind(account)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    text.map(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
        .transpose()
}

/// A stored email thread carries the same recipient identity as an outbound
/// notification addressed to that mailbox.
pub(super) async fn thread_address(
    db: &PgPool,
    user: &str,
    thread: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT address FROM email_channel_messages
          WHERE user_id = $1::uuid AND thread_key = $2 AND address IS NOT NULL
            AND direction = 'in' AND status = 'accepted'
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user)
    .bind(thread)
    .fetch_optional(db)
    .await
}

/// The draft that was sent under `message_id`: a reply answers the header,
/// while the draft's id is what was kept when it was written.
pub(super) async fn sent_draft(
    db: &PgPool,
    user: &str,
    message_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT m.id::text FROM email_channel_messages e JOIN mail_messages m ON m.id = e.mail_message_id
          WHERE e.user_id = $1::uuid AND e.direction = 'out' AND e.status = 'drafted'
            AND m.message_id_header = $2 LIMIT 1",
    )
    .bind(user)
    .bind(message_id)
    .fetch_optional(db)
    .await
}

/// `linkedUser`: the active local user this address is linked to.
async fn linked_user(db: &PgPool, address: &str) -> Result<Option<String>, String> {
    let Some(id) = inbound::find_user(db, "email", address)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let active: Option<bool> =
        sqlx::query_scalar("SELECT is_active FROM users WHERE id = $1::uuid")
            .bind(&id)
            .fetch_optional(db)
            .await
            .map_err(|e| e.to_string())?;
    Ok((active == Some(true)).then_some(id))
}

#[async_trait]
impl Channel for EmailChannel {
    fn kind(&self) -> &'static str {
        "email"
    }
    fn name(&self) -> &'static str {
        "Email"
    }
    fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }
    async fn webhook(&self, _: &HeaderMap, _: Bytes) -> Response {
        StatusCode::NOT_FOUND.into_response()
    }

    /// `send`: one reply to the sender of the mail it answers (`reply_to`,
    /// the channel's record) or of the thread's newest mail, only while that
    /// address is still linked to the conversation's user.
    async fn send(&self, channel_id: &str, msg: &Outbound) -> Result<String, String> {
        let (cfg, mailbox) = self.current().ok_or("Email channel not connected")?;
        let state = self.state()?;
        let db = state.db().map_err(|e| format!("{e:?}"))?;
        let target = Store(db)
            .reply_target(&mailbox.account.id, channel_id, msg.reply_to.as_deref())
            .await
            .map_err(|e| e.to_string())?
            .ok_or("Email channel: no mail of this conversation to answer")?;
        let linked = linked_user(db, &target.address).await?;
        if target.user_id.is_none() || linked != target.user_id {
            return Err(
                "Email channel: the address of this conversation is no longer linked to its user"
                    .into(),
            );
        }
        let mut text = msg.content.clone();
        let ignored = {
            let mut all = lock(&self.ignored);
            all.iter()
                .position(|(id, _)| *id == target.id)
                .and_then(|i| all.remove(i))
        };
        if let Some((_, names)) = ignored {
            text.push_str("\n\n");
            text.push_str(&attachments_not_read(&names, names.len()));
        }
        self.reply(&cfg, &mailbox, &target, &text, None).await
    }

    fn stop(&self) {
        self.close();
    }
}

// ── Entry points ─────────────────────────────────────────────────

static CURRENT: Mutex<Option<Arc<EmailChannel>>> = Mutex::new(None);

/// Boot (`initializeChannels`, the email part): open the configured
/// mailbox, register the adapter and poll it. Nothing when not enabled.
pub(crate) async fn start(state: &Arc<AppState>) {
    tick(state).await;
}

/// One scheduled pass: follow a settings change (start, reopen or stop,
/// `reinitializeChannel('email')`), then check the mailbox.
pub(crate) async fn tick(state: &Arc<AppState>) {
    let wanted = Config::live(state).await;
    let existing = lock(&CURRENT).clone();
    let Some(cfg) = wanted else {
        if existing.is_some() {
            registry::unregister("email");
            *lock(&CURRENT) = None;
        }
        return;
    };
    if let Some(ch) = &existing
        && ch.current().is_some_and(|(c, _)| c == cfg)
    {
        ch.check().await;
        return;
    }
    if existing
        .as_ref()
        .is_some_and(|ch| lock(&ch.failed_for).as_ref() == Some(&cfg))
    {
        return; // the same config failed before: wait for a change
    }
    let ch = existing.unwrap_or_else(|| EmailChannel::new(Arc::downgrade(state)));
    ch.close();
    *lock(&CURRENT) = Some(Arc::clone(&ch));
    registry::register(ch.clone());
    if ch.open(cfg.clone()).await {
        tokio::spawn(Arc::clone(&ch).poll(cfg));
    }
}

/// For `crate::hostile`.
#[cfg(test)]
pub(crate) fn hostile_input(text: &str) {
    let _ = headers::parse_authentication_results(text);
    let _ = parsed_from(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_follows_the_schema_defaults_and_bounds() {
        let c = Config::from_service(|_| None);
        assert_eq!(
            (
                c.enabled,
                c.send,
                c.poll_seconds,
                c.max_message_bytes,
                c.max_per_sender_per_hour
            ),
            (false, false, 60, 10 * 1024 * 1024, 20)
        );
        let v = json!({ "emailChannel.enabled": true, "emailChannel.replyMode": "send", "emailChannel.accountId": " id ",
            "emailChannel.pollSeconds": 5, "emailChannel.allowedSenders": ["a@b.de"], "emailChannel.trustedAuthservIds": "mx.a, mx.b" });
        let c = Config::from_service(|k| v.get(k).cloned());
        assert!(c.enabled && c.send);
        assert_eq!(c.account_id, "id");
        assert_eq!(c.poll_seconds, 60, "out of range falls back");
        assert_eq!(c.trusted_authserv_ids, vec!["mx.a", "mx.b"]);
    }

    #[test]
    fn addresses_threads_and_notes() {
        assert_eq!(normalize_address(" Ann@Bücher.DE "), "ann@xn--bcher-kva.de");
        assert_eq!(normalize_address("nobody"), "nobody");
        let k = thread_key_for("u1", "<m@x>");
        assert_eq!(k.len(), 32);
        assert_eq!(k, thread_key_for("u1", "<m@x>"));
        assert_ne!(k, thread_key_for("u2", "<m@x>"));
        assert_eq!(
            attachments_not_read(&["a.pdf".into()], 3),
            "Attachments are not read by email: a.pdf and 2 more. To have Octipus work with a file, upload it in the Octipus web app."
        );
        assert!(account_problem(None).is_some());
    }
}
