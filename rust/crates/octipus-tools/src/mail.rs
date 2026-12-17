//! `mail` (src/tools/mail/index.ts): the caller's IMAP/POP3 mailboxes.
//!
//! The agent reads what the sync stored, saves drafts (never sent by
//! saving) and sends a draft over SMTP only with approval (`send` is ASK and
//! dangerous). Ported with the parts of src/core/mail the tool runs:
//! drafts.ts (recipients, replies, subject and body cleaning, a reply's
//! protection level), send.ts (`sendDraft`, `composeMessage`, the Sent copy),
//! hosts.ts (`pinMailHost`) and secrets.ts (`outgoingPassword`).
//!
//! The mail repository (`reposFor(context).mail`), the vault, the session
//! protection level (`readLevel`) and the email channel's configured mailbox
//! come through [`MailHost`]; [`PgMail`] is the Postgres one. SMTP goes
//! through lettre, the IMAP Sent copy over a minimal IMAP client (LOGIN,
//! LIST, APPEND).
//!
//! The message is composed like nodemailer's `MailComposer` (header order,
//! address quoting, Q/B choice, 7bit/quoted-printable/base64 choice) but not
//! byte for byte: encoded words and long lines are split at other places.
//! Decoded, the headers and body are the same.

use std::fmt::Write as _;
use std::future::Future;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use lettre::Address;
use lettre::transport::smtp::authentication::{Credentials, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{AsyncSmtpConnection, TlsParameters};
use lettre::transport::smtp::commands::{Data, Mail as MailFrom, Rcpt};
use lettre::transport::smtp::extension::{ClientId, Extension, MailBodyParameter, MailParameter};
use octipus_models::js;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::git::js_string;
use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};

pub mod connect;
pub mod pg;
pub use pg::PgMail;

const ID: &str = "mail";
/// Longest body `read_mail` hands the model.
const READ_MAX: usize = 20_000;
const BODY_MAX: usize = 100_000;
const QUOTE_MAX: usize = 4_000;
/// Most recipients (to and cc together) one message may have.
pub const MAX_RECIPIENTS: usize = 50;
const TIMEOUT: Duration = Duration::from_secs(30);
/// The longest one send (or one Sent copy) may take.
const SEND_DEADLINE: Duration = Duration::from_mins(3);
const STATUSES: [&str; 5] = ["received", "draft", "sending", "sent", "failed"];
const NEXT: &str =
    "The draft is saved, not sent. Send it with send_mail_draft once the owner wants it sent.";

/// `MailAddress`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAddress {
    /// `None`: no `name` key; `Some(None)`: a stored `"name": null`, kept
    /// as Node keeps it (answers and `claimForSend`'s jsonb compare see it).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    pub address: String,
}

/// A key that is present, `null` included.
#[allow(clippy::option_option)] // absent vs null: Node keeps both apart
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

/// `MailServer`: one side of an account's connection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MailServer {
    pub host: String,
    pub port: u16,
    /// `tls`, `starttls` or `none`.
    pub security: String,
    pub username: String,
}

/// The `mail_accounts` row fields the tool reads. Dates are ISO strings
/// (`Date.toJSON()`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAccount {
    pub id: String,
    pub label: String,
    pub address: String,
    pub display_name: Option<String>,
    /// `imap` or `pop3`.
    pub protocol: String,
    pub incoming: MailServer,
    pub outgoing: Option<MailServer>,
    pub enabled: bool,
    pub default_protection_level: Option<i64>,
    pub local_network: bool,
    pub last_sync_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailAttachment {
    pub filename: String,
    pub content_type: String,
    pub size: i64,
}

/// The `mail_messages` row fields the tool reads. In a list the bodies are
/// left empty (`MailSummaryRow`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailMessage {
    pub id: String,
    pub account_id: String,
    pub status: String,
    pub from_address: Option<MailAddress>,
    pub to_addresses: Vec<MailAddress>,
    pub cc_addresses: Vec<MailAddress>,
    pub reply_to: Vec<MailAddress>,
    pub subject: String,
    pub snippet: String,
    #[serde(default)]
    pub body_text: String,
    #[serde(default)]
    pub body_html: Option<String>,
    /// ISO, `Date.toJSON()`.
    pub date: String,
    pub unread: bool,
    pub attachments: Vec<MailAttachment>,
    pub protection_level: Option<i64>,
    pub message_id_header: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub error: Option<String>,
}

/// `MailDraftWrite`: what a draft's author composes.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailDraftWrite {
    pub to_addresses: Vec<MailAddress>,
    pub cc_addresses: Vec<MailAddress>,
    pub subject: String,
    pub body_text: String,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
}

/// `MailListFilter` as the tool fills it.
#[derive(Clone, Debug, Default)]
pub struct MailListFilter {
    pub account_id: Option<String>,
    pub status: Option<String>,
    pub unread: bool,
    pub q: Option<String>,
    pub limit: i64,
    /// `maxLevel`: only messages at or below this level (none counts as 4).
    pub max_level: Option<i64>,
    /// `before`: older than this (ISO date, id) in list order.
    pub before: Option<(String, String)>,
}

/// `finishSend`'s outcome.
#[derive(Clone, Debug)]
pub enum SendOutcome {
    Sent { message_id_header: String },
    Failed { error: String },
}

/// What the tool needs from the rest of the install. Every `Err` is the
/// message of what Node's counterpart throws.
pub trait MailHost: Send + Sync + 'static {
    /// `MailRepo.accounts()` in the context's scope, by label.
    fn accounts(
        &self,
        ctx: &ToolContext,
    ) -> impl Future<Output = Result<Vec<MailAccount>, String>> + Send;
    /// `MailRepo.account(id)`.
    fn account(
        &self,
        ctx: &ToolContext,
        id: &str,
    ) -> impl Future<Output = Result<Option<MailAccount>, String>> + Send;
    /// `MailRepo.list(filter)`, newest first.
    fn list(
        &self,
        ctx: &ToolContext,
        filter: MailListFilter,
    ) -> impl Future<Output = Result<Vec<MailMessage>, String>> + Send;
    /// `MailRepo.message(id)`.
    fn message(
        &self,
        ctx: &ToolContext,
        id: &str,
    ) -> impl Future<Output = Result<Option<MailMessage>, String>> + Send;
    /// `MailRepo.createDraft(account, data, protectionLevel)`; `None` is
    /// the argument left out (the account's default).
    fn create_draft(
        &self,
        ctx: &ToolContext,
        account: &MailAccount,
        data: MailDraftWrite,
        protection_level: Option<Option<i64>>,
    ) -> impl Future<Output = Result<MailMessage, String>> + Send;
    /// `MailRepo.claimForSend(id, expected)`.
    fn claim_for_send(
        &self,
        ctx: &ToolContext,
        id: &str,
        expected: &MailMessage,
    ) -> impl Future<Output = Result<Option<MailMessage>, String>> + Send;
    /// `finishSend(id, outcome)`.
    fn finish_send(
        &self,
        id: &str,
        outcome: SendOutcome,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// The vault system secret `mail:<accountId>:<side>`.
    fn password(
        &self,
        account_id: &str,
        side: &str,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;
    /// `readLevel(context, level)`: raises the session's level, returns the
    /// level the agent sees.
    fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64>;
    /// `emailChannel.accountId` (trimmed, `None` when unset).
    fn channel_account_id(&self) -> Option<String>;
}

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List mail accounts and read their messages",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "draft",
        description: "Save drafts (nothing is sent)",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "send",
        description: "Send a draft to its recipients",
        default_level: Level::Ask,
        dangerous: true,
    },
];

fn handlers() -> Vec<Handler> {
    let s = |n, d, r| (n, "string", d, r, None);
    let mut list = Handler {
        name: "list_mail",
        description: "List messages, newest first. Default: received mail of every account.",
        parameters: parameter_schema(&[
            s("account_id", "Only this account", false),
            s(
                "status",
                "received (default), draft, sent, failed, or all",
                false,
            ),
            (
                "unread",
                "boolean",
                "Only unread received mail",
                false,
                None,
            ),
            s(
                "query",
                "Text to match in subject, preview and sender",
                false,
            ),
            (
                "limit",
                "number",
                "Max messages (default 20, at most 100)",
                false,
                None,
            ),
        ]),
        permission_action: "read",
    };
    let mut statuses: Vec<Value> = STATUSES.iter().map(|s| Value::from(*s)).collect();
    statuses.push("all".into());
    list.parameters["properties"]["status"]["enum"] = Value::Array(statuses);
    vec![
        Handler {
            name: "list_mail_accounts",
            description: "The mailboxes you can read: personally your own, in a space the space's functional mailboxes.",
            parameters: parameter_schema(&[]),
            permission_action: "read",
        },
        list,
        Handler {
            name: "read_mail",
            description: "Read one message: sender, recipients, subject, text and attachment names.",
            parameters: parameter_schema(&[s("id", "The message id", true)]),
            permission_action: "read",
        },
        Handler {
            name: "save_mail_draft",
            description: "Save a draft. With reply_to, a reply to that received message (recipients, subject and threading taken from it, the original quoted). Otherwise a new message from account_id to the given recipients. Saving never sends.",
            parameters: parameter_schema(&[
                s("reply_to", "Id of the received message to answer", false),
                (
                    "reply_all",
                    "boolean",
                    "With reply_to: also to the other recipients (cc)",
                    false,
                    None,
                ),
                s(
                    "account_id",
                    "For a new message: the account to send from",
                    false,
                ),
                s(
                    "to",
                    "For a new message: recipients, comma-separated (\"a@x.de, Jane <j@y.de>\")",
                    false,
                ),
                s(
                    "cc",
                    "For a new message: cc recipients, comma-separated",
                    false,
                ),
                s("subject", "For a new message: the subject", false),
                s(
                    "body",
                    "The text (for a reply: your answer only; the original is quoted below it)",
                    true,
                ),
            ]),
            permission_action: "draft",
        },
        Handler {
            name: "send_mail_draft",
            description: "Send a saved draft to its recipients. Asks the owner for approval first.",
            parameters: parameter_schema(&[s("id", "The draft id", true)]),
            permission_action: "send",
        },
    ]
}

/// The `mail` tool group over a [`MailHost`].
pub struct Mail<H> {
    host: Arc<H>,
    handlers: Vec<Handler>,
}

impl<H: MailHost> Mail<H> {
    #[must_use]
    pub fn new(host: H) -> Self {
        Self {
            host: Arc::new(host),
            handlers: handlers(),
        }
    }

    /// The host the group runs over.
    #[must_use]
    pub fn host(&self) -> &H {
        &self.host
    }

    fn is_channel(&self, account_id: &str) -> bool {
        self.host
            .channel_account_id()
            .is_some_and(|id| !account_id.is_empty() && id == account_id)
    }

    fn summarize(&self, m: &MailMessage, ctx: &ToolContext) -> Value {
        let mut v = json!({
            "id": m.id,
            "accountId": m.account_id,
            "status": m.status,
            "from": m.from_address,
            "to": m.to_addresses,
            "subject": m.subject,
            "preview": m.snippet,
            "date": m.date,
            "unread": m.unread,
            "attachments": m.attachments.len(),
        });
        // `undefined` (module off) drops the key, as JSON.stringify does.
        if let Some(level) = self.host.read_level(&ctx.session_id, m.protection_level) {
            v["protectionLevel"] = level.into();
        }
        v
    }

    async fn exec(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let fail = ToolError::Failed;
        let string = |k: &str| args.get(k).and_then(Value::as_str);
        match name {
            "list_mail_accounts" => {
                let accounts = self.host.accounts(ctx).await.map_err(fail)?;
                let accounts: Vec<Value> = accounts
                    .iter()
                    .filter(|a| !self.is_channel(&a.id))
                    .map(summarize_account)
                    .collect();
                Ok(json!({ "accounts": accounts }))
            }
            "list_mail" => {
                let status = string("status").unwrap_or("received");
                if string("account_id").is_some_and(|id| self.is_channel(id)) {
                    return Ok(json!({ "messages": [] }));
                }
                let filter = MailListFilter {
                    account_id: string("account_id").map(str::to_owned),
                    status: match status {
                        "all" => None,
                        s if STATUSES.contains(&s) => Some(s.to_owned()),
                        _ => Some("received".into()),
                    },
                    unread: args.get("unread") == Some(&Value::Bool(true)),
                    q: string("query").map(str::to_owned),
                    limit: clamp_limit(args.get("limit"), 20),
                    ..MailListFilter::default()
                };
                let rows = self.host.list(ctx, filter).await.map_err(fail)?;
                let messages: Vec<Value> = rows
                    .iter()
                    .filter(|m| !self.is_channel(&m.account_id))
                    .map(|m| self.summarize(m, ctx))
                    .collect();
                Ok(json!({ "messages": messages }))
            }
            "read_mail" => {
                let id = js_string(args.get("id").unwrap_or(&Value::Null));
                let row = self.host.message(ctx, &id).await.map_err(fail)?;
                let Some(row) = row.filter(|r| !self.is_channel(&r.account_id)) else {
                    return Err(fail("Message not found".into()));
                };
                let len = js::utf16_len(&row.body_text);
                let text = if len > READ_MAX {
                    format!(
                        "{}\n[… {} more characters]",
                        js_slice(&row.body_text, READ_MAX),
                        len - READ_MAX
                    )
                } else {
                    row.body_text.clone()
                };
                let mut v = self.summarize(&row, ctx);
                v["cc"] = json!(row.cc_addresses);
                v["replyTo"] = json!(row.reply_to);
                v["text"] = text.into();
                v["attachments"] = row
                    .attachments
                    .iter()
                    .map(|a| json!({ "filename": a.filename, "contentType": a.content_type, "size": a.size }))
                    .collect();
                v["error"] = json!(row.error);
                Ok(v)
            }
            "save_mail_draft" => self.save_draft(args, ctx).await,
            "send_mail_draft" => {
                let id = js_string(args.get("id").unwrap_or(&Value::Null));
                let draft = self.host.message(ctx, &id).await.map_err(fail)?;
                if draft.is_some_and(|d| self.is_channel(&d.account_id)) {
                    return Err(fail("Not sent: Draft not found".into()));
                }
                match self.send_draft(ctx, &id, None).await {
                    Ok(()) => Ok(json!({ "sent": true, "id": id })),
                    Err(SendError::Mail(m)) => Err(fail(format!("Not sent: {m}"))),
                    Err(SendError::Other(m)) => Err(fail(m)),
                }
            }
            _ => Err(fail(format!("Unknown handler {name}"))),
        }
    }

    async fn save_draft(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let fail = ToolError::Failed;
        let string = |k: &str| args.get(k).and_then(Value::as_str);
        if let Some(reply_to) = string("reply_to").filter(|s| !s.is_empty()) {
            let original = self.host.message(ctx, reply_to).await.map_err(fail)?;
            let Some(original) =
                original.filter(|o| o.status == "received" && !self.is_channel(&o.account_id))
            else {
                return Err(fail("Message not found".into()));
            };
            let Some(account) = self
                .host
                .account(ctx, &original.account_id)
                .await
                .map_err(fail)?
            else {
                return Err(fail("Mail account not found".into()));
            };
            let body = js_string(args.get("body").unwrap_or(&Value::from("")));
            let all = args.get("reply_all") == Some(&Value::Bool(true));
            let write = reply_draft(&account, &original, &body, all).map_err(fail)?;
            let level = reply_protection_level(&account, &original);
            let draft = self
                .host
                .create_draft(ctx, &account, write, Some(level))
                .await
                .map_err(fail)?;
            return Ok(json!({ "draft": self.summarize(&draft, ctx), "next": NEXT }));
        }
        let account = match string("account_id").filter(|id| !self.is_channel(id)) {
            Some(id) => self.host.account(ctx, id).await.map_err(fail)?,
            None => None,
        };
        let Some(account) = account else {
            return Err(fail("Name the account to send from (account_id, from list_mail_accounts) or a message to reply to (reply_to)".into()));
        };
        let to = parse_recipients(args.get("to")).map_err(fail)?;
        if to.is_empty() {
            return Err(fail("A new message needs at least one recipient".into()));
        }
        let write = MailDraftWrite {
            to_addresses: to,
            cc_addresses: parse_recipients(args.get("cc")).map_err(fail)?,
            subject: clean_subject(args.get("subject")),
            body_text: clean_body(args.get("body")),
            in_reply_to: None,
            references: None,
        };
        let draft = self
            .host
            .create_draft(ctx, &account, write, None)
            .await
            .map_err(fail)?;
        Ok(json!({ "draft": self.summarize(&draft, ctx), "next": NEXT }))
    }

    /// `sendDraft(repo, id, expectedRevision)`: `expected` is the draft as
    /// it was reviewed; a draft changed since is refused.
    ///
    /// # Errors
    /// [`SendError::Mail`] for what Node's `MailSendError` reports.
    pub async fn send_draft(
        &self,
        ctx: &ToolContext,
        id: &str,
        expected: Option<&MailMessage>,
    ) -> Result<(), SendError> {
        self.send_draft_with(ctx, id, expected, &[]).await.map(drop)
    }

    /// `sendDraft(repo, id, expectedRevision, { headers })`: the sent
    /// message's `Message-ID`. A reply drafted in the email channel's
    /// mailbox is marked `Auto-Submitted: auto-replied` (RFC 3834) even when
    /// a person sends it; `headers` come on top.
    ///
    /// # Errors
    /// As [`Mail::send_draft`].
    pub async fn send_draft_with(
        &self,
        ctx: &ToolContext,
        id: &str,
        expected: Option<&MailMessage>,
        headers: &[(&str, &str)],
    ) -> Result<String, SendError> {
        let other = SendError::Other;
        let mail = |m: &str| SendError::Mail(m.to_owned());
        let draft = match self.host.message(ctx, id).await.map_err(other)? {
            None => return Err(mail("Draft not found")),
            Some(d) if d.status != "draft" && d.status != "failed" => {
                return Err(mail("This message is not a draft"));
            }
            Some(d) => d,
        };
        if expected.is_some_and(|e| revision(e) != revision(&draft)) {
            return Err(mail(
                "The draft changed after review. Reload it and review the new content before sending.",
            ));
        }
        let Some(account) = self
            .host
            .account(ctx, &draft.account_id)
            .await
            .map_err(other)?
        else {
            return Err(mail("Mail account not found"));
        };
        let Some(outgoing) = account.outgoing.clone() else {
            return Err(mail("This mail account has no outgoing server"));
        };
        check_recipients(&draft).map_err(SendError::Mail)?;
        let Some(claimed) = self
            .host
            .claim_for_send(ctx, id, &draft)
            .await
            .map_err(other)?
        else {
            return Err(mail(
                "The draft changed or is already being sent. Reload it before trying again.",
            ));
        };
        if let Err(e) = check_recipients(&claimed) {
            self.host
                .finish_send(id, SendOutcome::Failed { error: e.clone() })
                .await
                .map_err(other)?;
            return Err(SendError::Mail(e));
        }
        let mut extra: Vec<(&str, &str)> = Vec::new();
        if claimed
            .in_reply_to
            .as_deref()
            .is_some_and(|v| !v.is_empty())
            && self.is_channel(&account.id)
        {
            extra.push(("Auto-Submitted", "auto-replied"));
        }
        for &(name, value) in headers {
            extra.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
            extra.push((name, value));
        }
        let composed = match self.deliver(&account, &outgoing, &claimed, &extra).await {
            Ok(c) => c,
            Err(message) => {
                let error = js_slice(&collapse_space(&message), 300).to_owned();
                self.host
                    .finish_send(
                        id,
                        SendOutcome::Failed {
                            error: error.clone(),
                        },
                    )
                    .await
                    .map_err(other)?;
                return Err(SendError::Mail(error));
            }
        };
        // Accepted by the server: from here on it is sent.
        let message_id_header = composed.message_id_header.clone();
        self.host
            .finish_send(
                id,
                SendOutcome::Sent {
                    message_id_header: message_id_header.clone(),
                },
            )
            .await
            .map_err(other)?;
        tracing::info!(
            account_id = %account.id,
            recipients = composed.envelope_to.len(),
            "mail: message sent"
        );
        // Best-effort, after the answer (Node's `void appendToSent`).
        let host = Arc::clone(&self.host);
        tokio::spawn(async move { append_to_sent(&*host, &account, &composed.raw).await });
        Ok(message_id_header)
    }

    /// `sendUnstored(account, message, headers)`: compose and send without
    /// a row or a Sent copy (the email channel's link code); the
    /// `Message-ID`.
    ///
    /// # Errors
    /// [`SendError::Mail`]: no outgoing server, bad recipients, or the send
    /// failed (one line, at most 300 characters).
    pub async fn send_unstored(
        &self,
        account: &MailAccount,
        message: &MailMessage,
        headers: &[(&str, &str)],
    ) -> Result<String, SendError> {
        let Some(outgoing) = account.outgoing.clone() else {
            return Err(SendError::Mail(
                "This mail account has no outgoing server".into(),
            ));
        };
        check_recipients(message).map_err(SendError::Mail)?;
        self.deliver(account, &outgoing, message, headers)
            .await
            .map(|c| c.message_id_header)
            .map_err(|e| SendError::Mail(js_slice(&collapse_space(&e), 300).to_owned()))
    }

    /// The `try` block of `sendDraft`: password, host, compose, SMTP.
    async fn deliver(
        &self,
        account: &MailAccount,
        outgoing: &MailServer,
        claimed: &MailMessage,
        headers: &[(&str, &str)],
    ) -> Result<Composed, String> {
        let password = outgoing_password(&*self.host, account)
            .await?
            .filter(|p| !p.is_empty())
            .ok_or("No password is stored for the outgoing server")?;
        let pinned =
            pin_mail_host(&outgoing.host, &outgoing.security, account.local_network).await?;
        let composed = compose_message_with(account, claimed, headers);
        let from: Address = composed.envelope_from.parse().map_err(|e| format!("{e}"))?;
        let to = composed
            .envelope_to
            .iter()
            .map(|a| a.parse::<Address>().map_err(|e| format!("{e}")))
            .collect::<Result<Vec<_>, _>>()?;
        let servername = pinned.servername.clone().unwrap_or(pinned.address.clone());
        let tls = match outgoing.security.as_str() {
            "tls" | "starttls" => Some((
                outgoing.security == "tls",
                TlsParameters::new(servername).map_err(|e| e.to_string())?,
            )),
            _ => None,
        };
        let credentials = Credentials::new(outgoing.username.clone(), password);
        let work = smtp_send(
            &pinned.address,
            outgoing.port,
            tls,
            &credentials,
            &from,
            &to,
            &composed.raw,
        );
        match tokio::time::timeout(SEND_DEADLINE, work).await {
            // The server may have taken the message before it went quiet.
            Err(_) => Err("The server did not finish in time; the message may have gone out. Check the Sent folder before sending it again.".into()),
            Ok(Err(e)) => Err(smtp_error(&e, &pinned.address, outgoing.port)),
            Ok(Ok(())) => Ok(composed),
        }
    }
}

/// One SMTP session the way nodemailer runs it: connect (implicit TLS when
/// `tls.0`, STARTTLS otherwise), AUTH, MAIL FROM, one RCPT TO per recipient,
/// DATA. Rejected recipients are skipped while any is accepted; when every
/// one is rejected the error is the first temporary (4xx) rejection, else the
/// last one, as nodemailer's `_envelopeError` picks it.
async fn smtp_send(
    address: &str,
    port: u16,
    tls: Option<(bool, TlsParameters)>,
    credentials: &Credentials,
    from: &Address,
    to: &[Address],
    raw: &[u8],
) -> Result<(), lettre::transport::smtp::Error> {
    let hello = ClientId::default();
    let (wrapper, starttls) = match tls {
        Some((true, p)) => (Some(p), None),
        Some((false, p)) => (None, Some(p)),
        None => (None, None),
    };
    let mut conn =
        AsyncSmtpConnection::connect_tokio1((address, port), Some(TIMEOUT), &hello, wrapper, None)
            .await?;
    let result = async {
        if let Some(p) = starttls {
            conn.starttls(p, &hello).await?;
        }
        conn.auth(DEFAULT_MECHANISMS, credentials).await?;
        // Parameters only where the server announced them (nodemailer too).
        let info = conn.server_info();
        let mut options = Vec::new();
        if info.supports_feature(Extension::SmtpUtfEight)
            && !std::iter::once(from)
                .chain(to)
                .all(|a| a.to_string().is_ascii())
        {
            options.push(MailParameter::SmtpUtfEight);
        }
        if info.supports_feature(Extension::EightBitMime) && !raw.is_ascii() {
            options.push(MailParameter::Body(MailBodyParameter::EightBitMime));
        }
        conn.command(MailFrom::new(Some(from.clone()), options))
            .await?;
        let mut accepted = false;
        let mut deferred = None;
        let mut last = None;
        for rcpt in to {
            match conn.command(Rcpt::new(rcpt.clone(), vec![])).await {
                Ok(_) => accepted = true,
                Err(e) if e.is_transient() => {
                    deferred.get_or_insert(e);
                }
                Err(e) if e.is_permanent() => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        if !accepted && let Some(e) = deferred.or(last) {
            return Err(e);
        }
        conn.command(Data).await?;
        conn.message(raw).await?;
        Ok(())
    }
    .await;
    match &result {
        Ok(()) => {
            let _ = conn.quit().await;
        }
        Err(_) => conn.abort().await,
    }
    result
}

impl<H: MailHost> ToolGroup for Mail<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.exec(name, args, ctx))
    }
}

/// `mailDraftRevision`'s fields: equal revisions, equal fields.
fn revision(m: &MailMessage) -> impl PartialEq + '_ {
    (
        &m.to_addresses,
        &m.cc_addresses,
        &m.subject,
        &m.body_text,
        &m.body_html,
        &m.in_reply_to,
        &m.references,
    )
}

/// Why [`Mail::send_draft`] did not send.
#[derive(Debug)]
pub enum SendError {
    /// `MailSendError`: answered as "Not sent: …".
    Mail(String),
    /// Anything else (the repository failing), passed on as is.
    Other(String),
}

fn summarize_account(a: &MailAccount) -> Value {
    json!({
        "id": a.id,
        "label": a.label,
        "address": a.address,
        "protocol": a.protocol,
        "canSend": a.outgoing.is_some(),
        "enabled": a.enabled,
        "lastSyncAt": a.last_sync_at,
        "lastError": a.last_error,
    })
}

/// `clampLimit`: a finite number floored into 1..=100, else `fallback`.
fn clamp_limit(value: Option<&Value>, fallback: i64) -> i64 {
    #[allow(clippy::cast_possible_truncation)] // clamped right after
    let n = value
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
        .map_or(fallback, |f| f.floor().clamp(-1e15, 1e15) as i64);
    n.clamp(1, 100)
}

/// `s.slice(0, n)` in UTF-16 units (a split surrogate pair is kept whole).
fn js_slice(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n)]
}

/// `s.replace(/\s+/g, ' ').trim()`.
fn collapse_space(s: &str) -> String {
    s.split(js::js_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

// ── drafts.ts ──────────────────────────────────────────────────────

/// A character `ADDRESS_RE`'s classes allow.
fn address_char(c: char) -> bool {
    !js::js_space(c) && !"@<>()\",;:\\[]".contains(c)
}

/// `isMailAddress`: one @, no spaces, brackets or line breaks, a dot inside
/// the domain.
#[must_use]
pub fn is_mail_address(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    js::utf16_len(value) <= 320
        && !local.is_empty()
        && local.chars().all(address_char)
        && domain.chars().all(address_char)
        && domain
            .char_indices()
            .any(|(i, c)| c == '.' && i > 0 && i + 1 < domain.len())
}

/// `parseRecipients`.
///
/// # Errors
/// `MailInputError`'s message naming the first entry that is not an address.
pub fn parse_recipients(input: Option<&Value>) -> Result<Vec<MailAddress>, String> {
    static NAMED: OnceLock<Option<regress::Regex>> = OnceLock::new();
    let named = NAMED
        .get_or_init(|| regress::Regex::new(r#"^\s*"?([^"<]*?)"?\s*<([^>]+)>\s*$"#).ok())
        .as_ref()
        .ok_or("recipient pattern")?;
    let items: Vec<Value> = match input {
        Some(Value::String(s)) => s.split([',', ';', '\n']).map(Value::from).collect(),
        Some(Value::Array(a)) => a.clone(),
        None | Some(Value::Null) => Vec::new(),
        Some(other) => vec![other.clone()],
    };
    let mut out: Vec<MailAddress> = Vec::new();
    for item in &items {
        let (name, address) = match item {
            Value::String(s) => {
                let v = js::trim(s);
                if v.is_empty() {
                    continue;
                }
                match named.find(v) {
                    Some(m) => {
                        let name = m
                            .group(1)
                            .map(|r| js::trim(&v[r]).to_owned())
                            .filter(|n| !n.is_empty());
                        let address = m.group(2).map_or("", |r| &v[r]);
                        (name, js::trim(address).to_owned())
                    }
                    None => (None, v.to_owned()),
                }
            }
            Value::Object(o) if o.get("address").is_some_and(Value::is_string) => {
                let address = js::trim(o["address"].as_str().unwrap_or_default()).to_owned();
                let name = o
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|n| js::trim(n).to_owned())
                    .filter(|n| !n.is_empty());
                (name, address)
            }
            _ => return Err("A recipient is not an email address".into()),
        };
        if !is_mail_address(&address) {
            return Err(format!("Not an email address: {}", js_slice(&address, 100)));
        }
        let clean = name.map(|n| {
            js_slice(
                js::trim(&replace_runs(&n, &['\r', '\n', '"', '<', '>'])),
                200,
            )
            .to_owned()
        });
        let lower = address.to_lowercase();
        if !out.iter().any(|a| a.address.to_lowercase() == lower) {
            out.push(MailAddress {
                name: clean.filter(|c| !c.is_empty()).map(Some),
                address,
            });
        }
    }
    Ok(out)
}

/// `s.replace(/[<chars>]+/g, ' ')`.
fn replace_runs(s: &str, chars: &[char]) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_run = false;
    for c in s.chars() {
        if chars.contains(&c) {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

/// `cleanSubject`: one line, capped.
#[must_use]
pub fn clean_subject(value: Option<&Value>) -> String {
    let Some(s) = value.and_then(Value::as_str) else {
        return String::new();
    };
    let out = replace_runs(s, &['\r', '\n']);
    js_slice(js::trim(&out), 500).to_owned()
}

/// `cleanBody`: CRLF to LF, capped.
#[must_use]
pub fn clean_body(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).map_or_else(String::new, |s| {
        js_slice(&s.replace("\r\n", "\n"), BODY_MAX).to_owned()
    })
}

/// `effectiveProtectionLevel(level)`: 1..=4, else unclear (4).
fn effective_level(level: Option<i64>) -> i64 {
    level.filter(|l| (1..=4).contains(l)).unwrap_or(4)
}

/// `replyProtectionLevel`: never below the original's.
fn reply_protection_level(account: &MailAccount, original: &MailMessage) -> Option<i64> {
    account
        .default_protection_level
        .map(|d| d.max(effective_level(original.protection_level)))
}

/// `replySubject`: "Re: <subject>" without stacking a second one.
#[must_use]
pub fn reply_subject(subject: &str) -> String {
    let s = js::trim(subject);
    let s = if s.is_empty() { "(no subject)" } else { s };
    let prefixed = s.get(..2).is_some_and(|p| {
        let p = p.to_ascii_lowercase();
        (p == "re" || p == "aw") && s[2..].trim_start_matches(js::js_space).starts_with(':')
    });
    if prefixed {
        s.to_owned()
    } else {
        format!("Re: {s}")
    }
}

fn quote(original: &MailMessage) -> String {
    let who = original.from_address.as_ref().map_or_else(
        || "The sender".to_owned(),
        |a| match &a.name {
            Some(Some(n)) if !n.is_empty() => format!("{n} <{}>", a.address),
            _ => a.address.clone(),
        },
    );
    let text = if js::utf16_len(&original.body_text) > QUOTE_MAX {
        format!("{}\n[…]", js_slice(&original.body_text, QUOTE_MAX))
    } else {
        original.body_text.clone()
    };
    let when = original
        .date
        .get(..16)
        .unwrap_or(&original.date)
        .replace('T', " ");
    let quoted: Vec<String> = text.split('\n').map(|l| format!("> {l}")).collect();
    format!("{when} UTC, {who}:\n{}", quoted.join("\n"))
}

/// `replyDraft`: to the Reply-To or sender, with `all` the other
/// recipients in cc, threaded, the original quoted below `body`.
///
/// # Errors
/// `MailInputError`'s message when there is no one to answer.
pub fn reply_draft(
    account: &MailAccount,
    original: &MailMessage,
    body: &str,
    all: bool,
) -> Result<MailDraftWrite, String> {
    let own = account.address.to_lowercase();
    let base = if original.reply_to.is_empty() {
        original.from_address.iter().cloned().collect()
    } else {
        original.reply_to.clone()
    };
    let to: Vec<MailAddress> = base
        .into_iter()
        .filter(|a| a.address.to_lowercase() != own)
        .collect();
    if to.is_empty() {
        return Err("The message has no sender to reply to".into());
    }
    let cc: Vec<MailAddress> = if all {
        original
            .to_addresses
            .iter()
            .chain(&original.cc_addresses)
            .filter(|a| {
                let addr = a.address.to_lowercase();
                addr != own && !to.iter().any(|t| t.address.to_lowercase() == addr)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let mut unique: Vec<MailAddress> = Vec::new();
    for a in cc {
        if !unique
            .iter()
            .any(|b| b.address.to_lowercase() == a.address.to_lowercase())
        {
            unique.push(a);
        }
    }
    unique.truncate(49);
    let joined = [&original.references, &original.message_id_header]
        .into_iter()
        .filter_map(|v| v.as_deref().filter(|s| !s.is_empty()))
        .collect::<Vec<_>>()
        .join(" ");
    let len = js::utf16_len(&joined);
    let references = (!joined.is_empty())
        .then(|| joined[js::utf16_to_byte(&joined, len.saturating_sub(4000))..].to_owned());
    let cleaned = clean_body(Some(&Value::from(body)));
    let body_text = format!(
        "{}\n\n{}",
        cleaned.trim_end_matches(js::js_space),
        quote(original)
    );
    Ok(MailDraftWrite {
        to_addresses: to,
        cc_addresses: unique,
        subject: reply_subject(&original.subject),
        body_text: js_slice(&body_text, BODY_MAX).to_owned(),
        in_reply_to: original.message_id_header.clone(),
        references,
    })
}

// ── secrets.ts, hosts.ts ───────────────────────────────────────────

/// `outgoingPassword`: its own, or the incoming one on the same host.
async fn outgoing_password<H: MailHost>(
    host: &H,
    account: &MailAccount,
) -> Result<Option<String>, String> {
    let own = host.password(&account.id, "outgoing").await?;
    let same_host = account
        .outgoing
        .as_ref()
        .is_some_and(|o| o.host == account.incoming.host);
    if own.as_deref().is_some_and(|p| !p.is_empty()) || !same_host {
        return Ok(own);
    }
    host.password(&account.id, "incoming").await
}

/// `PinnedHost`.
#[derive(Clone, Debug)]
pub struct PinnedHost {
    pub address: String,
    pub servername: Option<String>,
    pub local: bool,
}

/// `pinMailHost`: resolve once, refuse a local host without the admin's
/// allowance and an unencrypted one off the local network.
///
/// # Errors
/// `MailHostError`'s message.
pub async fn pin_mail_host(
    raw_host: &str,
    security: &str,
    local_network: bool,
) -> Result<PinnedHost, String> {
    let lower = js::trim(raw_host).to_lowercase();
    let host = lower.strip_prefix('[').unwrap_or(&lower);
    let host = host.strip_suffix(']').unwrap_or(host);
    if host.is_empty() || host.chars().any(|c| js::js_space(c) || c == '/') {
        return Err("The host name is not valid".into());
    }
    if octipus_models::ssrf::non_standard_ip_literal(host) {
        return Err(format!("Ambiguous IP address: {host}"));
    }
    let pinned = if let Ok(ip) = host.parse::<IpAddr>() {
        PinnedHost {
            address: host.to_owned(),
            servername: None,
            local: octipus_models::ssrf::is_private_ip(ip),
        }
    } else {
        let unresolved = || format!("The host {host} could not be resolved");
        let addresses: Vec<IpAddr> = tokio::net::lookup_host((host, 0))
            .await
            .map_err(|_| unresolved())?
            .map(|a| a.ip())
            .collect();
        let first = addresses.first().ok_or_else(unresolved)?;
        let local = host == "localhost"
            || host.ends_with(".localhost")
            || addresses
                .iter()
                .any(|a| octipus_models::ssrf::is_private_ip(*a));
        PinnedHost {
            address: first.to_string(),
            servername: Some(host.to_owned()),
            local,
        }
    };
    if pinned.local && !local_network {
        return Err(format!(
            "{raw_host} is on the local network; only an admin can set up a mailbox there"
        ));
    }
    if security == "none" && !pinned.local {
        return Err(format!(
            "An unencrypted connection to {raw_host} is refused; use TLS or STARTTLS"
        ));
    }
    Ok(pinned)
}

// ── send.ts ────────────────────────────────────────────────────────

/// `checkRecipients`.
fn check_recipients(draft: &MailMessage) -> Result<(), String> {
    if draft.to_addresses.is_empty() {
        return Err("The draft has no recipient".into());
    }
    if draft.to_addresses.len() + draft.cc_addresses.len() > MAX_RECIPIENTS {
        return Err(format!(
            "A message can have at most {MAX_RECIPIENTS} recipients"
        ));
    }
    Ok(())
}

/// A composed message: the same bytes go to SMTP and to the Sent folder.
pub struct Composed {
    pub raw: Vec<u8>,
    pub message_id_header: String,
    pub envelope_from: String,
    pub envelope_to: Vec<String>,
}

/// The domain of an address, for a Message-ID of our own.
fn domain_of(address: &str) -> String {
    let domain: String = address
        .rfind('@')
        .map(|at| &address[at + 1..])
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    if domain.is_empty() {
        "octipus.local".into()
    } else {
        domain
    }
}

/// nodemailer's `_getTextEncoding`: Q when Latin letters outnumber
/// binary/non-ASCII UTF-16 units, else B.
fn prefers_q(value: &str) -> bool {
    let (mut non_latin, mut latin) = (0usize, 0usize);
    for u in value.encode_utf16() {
        if matches!(u, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f) || u >= 0x80 {
            non_latin += 1;
        } else if (0x41..=0x5a).contains(&u) || (0x61..=0x7a).contains(&u) {
            latin += 1;
        }
    }
    non_latin < latin
}

/// RFC 2047 encoded words for `value` (Q or B as nodemailer picks), split
/// at character boundaries and folded.
fn encode_words(value: &str) -> String {
    // nodemailer's `encodeWords` keeps each word within 52 characters
    // (RFC 2047 allows 75): 12 for `=?UTF-8?X?` and `?=`, 40 for the text.
    let q = prefers_q(value);
    let cost = |s: &str| {
        if q {
            s.bytes()
                .map(|b| {
                    if b == b' ' || b.is_ascii_alphanumeric() {
                        1
                    } else {
                        3
                    }
                })
                .sum::<usize>()
        } else {
            s.len().div_ceil(3) * 4
        }
    };
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in value.chars() {
        let mut buf = [0u8; 4];
        let next = format!("{chunk}{}", c.encode_utf8(&mut buf));
        if !chunk.is_empty() && cost(&next) > 40 {
            words.push(std::mem::take(&mut chunk));
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(chunk);
    }
    words
        .iter()
        .map(|w| {
            if q {
                let mut out = String::from("=?UTF-8?Q?");
                for b in w.bytes() {
                    match b {
                        b' ' => out.push('_'),
                        b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => out.push(char::from(b)),
                        _ => {
                            let _ = write!(out, "={b:02X}");
                        }
                    }
                }
                out + "?="
            } else {
                format!(
                    "=?UTF-8?B?{}?=",
                    base64::engine::general_purpose::STANDARD.encode(w.as_bytes())
                )
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One header line as nodemailer's `buildHeaders` writes it: CR/LF in the
/// value become spaces, so a stored value can never start a header of its
/// own, and the line folds at whitespace before 76 characters (RFC 5322
/// §2.2.3). Unfolding gives back the value exactly.
fn header_line(name: &str, value: &str) -> String {
    let value = value.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let mut out = format!("{name}:");
    let start = out.len();
    let mut width = start;
    for word in value.split(' ') {
        if width > start && width + 1 + word.len() > 76 {
            out.push_str("\r\n ");
            width = 1;
        } else {
            out.push(' ');
            width += 1;
        }
        out.push_str(word);
        width += word.len();
    }
    out
}

/// Plain text for nodemailer: no non-ASCII, no control but TAB/LF/CR.
fn is_plain_text(value: &str) -> bool {
    !value.chars().any(|c| {
        matches!(c, '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}') || !c.is_ascii()
    })
}

/// `_encodeAddressName`.
fn address_name(name: &str) -> String {
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ')
    {
        name.to_owned()
    } else if name.chars().all(|c| matches!(c, ' '..='~')) {
        format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        encode_words(name)
    }
}

fn format_address(a: &MailAddress) -> String {
    match &a.name {
        Some(Some(n)) if !n.is_empty() => format!("{} <{}>", address_name(n), a.address),
        _ => a.address.clone(),
    }
}

/// `_encodeHeaderText`: encoded only when it has to be.
fn header_text(value: &str) -> String {
    if value.is_ascii() && !value.chars().any(|c| c.is_ascii_control() && c != '\t') {
        value.to_owned()
    } else {
        encode_words(value)
    }
}

/// Quoted-printable, 76-character lines, CRLF hard breaks.
fn quoted_printable(text: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        let bytes = line.as_bytes();
        let mut width = 0;
        for (j, &b) in bytes.iter().enumerate() {
            let last = j + 1 == bytes.len();
            let token = match b {
                b'=' => "=3D".to_owned(),
                b' ' | b'\t' if last => format!("={b:02X}"),
                b' ' | b'\t' | 33..=126 => char::from(b).to_string(),
                _ => format!("={b:02X}"),
            };
            if width + token.len() > 75 {
                out.push_str("=\r\n");
                width = 0;
            }
            width += token.len();
            out.push_str(&token);
        }
    }
    out
}

/// `composeMessage` without further headers.
#[must_use]
pub fn compose_message(account: &MailAccount, draft: &MailMessage) -> Composed {
    compose_message_with(account, draft, &[])
}

/// `composeMessage(account, draft, headers)`: `headers` (the email
/// channel's `Auto-Submitted`) follow `Date`; a line break in a value is
/// dropped, so no header can be injected.
#[must_use]
pub fn compose_message_with(
    account: &MailAccount,
    draft: &MailMessage,
    extra: &[(&str, &str)],
) -> Composed {
    let message_id_header = format!("<{}@{}>", uuid::Uuid::new_v4(), domain_of(&account.address));
    let from = MailAddress {
        name: account
            .display_name
            .clone()
            .filter(|n| !n.is_empty())
            .map(Some),
        address: account.address.clone(),
    };
    let list = |v: &[MailAddress]| v.iter().map(format_address).collect::<Vec<_>>().join(", ");
    let mut headers = vec![
        format!("From: {}", format_address(&from)),
        format!("To: {}", list(&draft.to_addresses)),
    ];
    if !draft.cc_addresses.is_empty() {
        headers.push(format!("Cc: {}", list(&draft.cc_addresses)));
    }
    if let Some(v) = draft.in_reply_to.as_deref().filter(|v| !v.is_empty()) {
        headers.push(format!("In-Reply-To: {v}"));
    }
    if let Some(v) = draft.references.as_deref().filter(|v| !v.is_empty()) {
        headers.push(format!("References: {v}"));
    }
    if !draft.subject.is_empty() {
        headers.push(format!("Subject: {}", header_text(&draft.subject)));
    }
    headers.push(format!("Message-ID: {message_id_header}"));
    headers.push(format!(
        "Date: {}",
        chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S +0000")
    ));
    for (name, value) in extra {
        let clean = |v: &str| v.replace(['\r', '\n'], " ");
        headers.push(format!(
            "{}: {}",
            clean(name).replace(':', ""),
            clean(value)
        ));
    }
    let text = &draft.body_text;
    let body = if text.is_empty() {
        headers.push("MIME-Version: 1.0".into());
        headers.push("Content-Type: text/plain".into());
        String::new()
    } else {
        let long_lines = text
            .split(['\r', '\n', '\u{2028}', '\u{2029}'])
            .any(|l| js::utf16_len(l) > 76);
        let (encoding, body) = if is_plain_text(text) && !long_lines {
            ("7bit", text.clone())
        } else if prefers_q(text) {
            (
                "quoted-printable",
                quoted_printable(&text.replace("\r\n", "\n")),
            )
        } else {
            let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
            let lines: Vec<&str> = b64
                .as_bytes()
                .chunks(76)
                .map(|c| std::str::from_utf8(c).unwrap_or_default())
                .collect();
            ("base64", lines.join("\r\n"))
        };
        headers.push(format!("Content-Transfer-Encoding: {encoding}"));
        headers.push("MIME-Version: 1.0".into());
        headers.push("Content-Type: text/plain; charset=utf-8".into());
        body
    };
    // nodemailer ends a non-empty body with CRLF.
    let end = if body.is_empty() { "" } else { "\r\n" };
    let headers: Vec<String> = headers
        .iter()
        .map(|h| {
            let (name, value) = h.split_once(": ").unwrap_or((h, ""));
            header_line(name, value)
        })
        .collect();
    let raw = format!("{}\r\n\r\n{body}{end}", headers.join("\r\n")).into_bytes();
    let mut envelope_to: Vec<String> = Vec::new();
    for a in draft.to_addresses.iter().chain(&draft.cc_addresses) {
        if !envelope_to.contains(&a.address) {
            envelope_to.push(a.address.clone());
        }
    }
    Composed {
        raw,
        message_id_header,
        envelope_from: account.address.clone(),
        envelope_to,
    }
}

/// nodemailer's error text: the server's response when there is one, the
/// socket error otherwise.
fn smtp_error(e: &lettre::transport::smtp::Error, address: &str, port: u16) -> String {
    use std::error::Error as _;
    if let Some(code) = e.status() {
        let text = e.source().map(ToString::to_string).unwrap_or_default();
        return format!("{code} {text}");
    }
    let mut source = e.source();
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::ConnectionRefused
        {
            return format!("connect ECONNREFUSED {address}:{port}");
        }
        source = err.source();
    }
    let message = e.to_string();
    if message.is_empty() {
        "The message could not be sent".into()
    } else {
        message
    }
}

// ── The Sent copy (IMAP APPEND) ────────────────────────────────────

/// `appendToSent`: a copy into the IMAP account's `\Sent` folder.
/// Best-effort: never fails.
async fn append_to_sent<H: MailHost>(host: &H, account: &MailAccount, raw: &[u8]) {
    if account.protocol != "imap" {
        return;
    }
    let work = async {
        let Some(password) = host.password(&account.id, "incoming").await? else {
            return Ok(());
        };
        if password.is_empty() {
            return Ok(());
        }
        let server = &account.incoming;
        let pinned = pin_mail_host(&server.host, &server.security, account.local_network).await?;
        let tcp = tokio::time::timeout(
            TIMEOUT,
            TcpStream::connect((pinned.address.as_str(), server.port)),
        )
        .await
        .map_err(|_| "connect timeout".to_owned())?
        .map_err(|e| e.to_string())?;
        let name = pinned.servername.clone().unwrap_or(pinned.address.clone());
        match server.security.as_str() {
            "tls" => imap_append(tls(tcp, &name).await?, server, &password, raw, true).await,
            "starttls" => {
                let mut plain = BufReader::new(tcp);
                imap_line(&mut plain).await?;
                plain
                    .get_mut()
                    .write_all(b"s0 STARTTLS\r\n")
                    .await
                    .map_err(|e| e.to_string())?;
                imap_tagged(&mut plain, "s0").await?;
                imap_append(
                    tls(plain.into_inner(), &name).await?,
                    server,
                    &password,
                    raw,
                    false,
                )
                .await
            }
            _ => imap_append(tcp, server, &password, raw, true).await,
        }
    };
    let outcome: Result<(), String> = match tokio::time::timeout(SEND_DEADLINE, work).await {
        Ok(r) => r,
        Err(_) => Err("The copy to Sent took too long and was stopped".into()),
    };
    if let Err(err) = outcome {
        tracing::debug!(account_id = %account.id, %err, "mail: no copy in the Sent folder");
    }
}

async fn tls(
    tcp: TcpStream,
    name: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    let config = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let server_name = tokio_rustls::rustls::pki_types::ServerName::try_from(name.to_owned())
        .map_err(|e| e.to_string())?;
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(server_name, tcp)
        .await
        .map_err(|e| e.to_string())
}

async fn imap_line<S: AsyncRead + Unpin>(s: &mut BufReader<S>) -> Result<String, String> {
    let mut line = String::new();
    let n = tokio::time::timeout(TIMEOUT, s.read_line(&mut line))
        .await
        .map_err(|_| "IMAP timeout".to_owned())?
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("IMAP connection closed".into());
    }
    Ok(line)
}

/// Lines up to the tagged completion; `Err` unless it is OK.
async fn imap_tagged<S: AsyncRead + Unpin>(
    s: &mut BufReader<S>,
    tag: &str,
) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    loop {
        let line = imap_line(s).await?;
        if let Some(rest) = line.strip_prefix(tag).and_then(|r| r.strip_prefix(' ')) {
            return if rest.to_ascii_uppercase().starts_with("OK") {
                Ok(lines)
            } else {
                Err(rest.trim().to_owned())
            };
        }
        lines.push(line);
    }
}

/// An IMAP quoted string.
fn imap_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The mailbox name of a `* LIST (flags) "delim" name` line with `\Sent`.
fn sent_mailbox(line: &str) -> Option<String> {
    let rest = line.strip_prefix("* LIST (")?;
    let (flags, rest) = rest.split_once(')')?;
    if !flags.split(' ').any(|f| f.eq_ignore_ascii_case("\\Sent")) {
        return None;
    }
    let rest = rest.trim_start();
    // The delimiter: a quoted character or NIL.
    let rest = if let Some(r) = rest.strip_prefix('"') {
        let r = r.strip_prefix('\\').unwrap_or(r);
        r.get(1..)?.strip_prefix('"')?
    } else {
        rest.strip_prefix("NIL")?
    };
    let name = rest.trim();
    Some(
        match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
            Some(q) => q.replace("\\\"", "\"").replace("\\\\", "\\"),
            None => name.to_owned(),
        },
    )
}

/// LOGIN, LIST, APPEND to the `\Sent` folder (when there is one), LOGOUT.
async fn imap_append<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    server: &MailServer,
    password: &str,
    raw: &[u8],
    greeting: bool,
) -> Result<(), String> {
    let mut s = BufReader::new(stream);
    let io = |e: std::io::Error| e.to_string();
    if greeting {
        imap_line(&mut s).await?;
    }
    let login = format!(
        "a1 LOGIN {} {}\r\n",
        imap_quote(&server.username),
        imap_quote(password)
    );
    s.get_mut().write_all(login.as_bytes()).await.map_err(io)?;
    imap_tagged(&mut s, "a1").await?;
    s.get_mut()
        .write_all(b"a2 LIST \"\" \"*\"\r\n")
        .await
        .map_err(io)?;
    let sent = imap_tagged(&mut s, "a2")
        .await?
        .iter()
        .find_map(|l| sent_mailbox(l.trim_end()));
    if let Some(sent) = sent {
        let append = format!(
            "a3 APPEND {} (\\Seen) {{{}}}\r\n",
            imap_quote(&sent),
            raw.len()
        );
        s.get_mut().write_all(append.as_bytes()).await.map_err(io)?;
        let go = imap_line(&mut s).await?;
        if !go.starts_with('+') {
            return Err(go.trim().to_owned());
        }
        s.get_mut().write_all(raw).await.map_err(io)?;
        s.get_mut().write_all(b"\r\n").await.map_err(io)?;
        imap_tagged(&mut s, "a3").await?;
    }
    s.get_mut().write_all(b"a4 LOGOUT\r\n").await.map_err(io)?;
    let _ = imap_tagged(&mut s, "a4").await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipients_parse_like_node() {
        let v = json!("Jane <J@y.de>, a@b.de; j@Y.DE");
        let mut got = parse_recipients(Some(&v)).unwrap();
        got.extend(
            parse_recipients(Some(
                &json!([{ "name": "Bob\r\n<x>", "address": " bob@c.de " }]),
            ))
            .unwrap(),
        );
        assert_eq!(
            serde_json::to_value(&got).unwrap(),
            json!([{ "name": "Jane", "address": "J@y.de" }, { "address": "a@b.de" }, { "name": "Bob x", "address": "bob@c.de" }])
        );
        assert_eq!(
            parse_recipients(Some(&json!("nope"))).unwrap_err(),
            "Not an email address: nope"
        );
        assert_eq!(
            parse_recipients(Some(&json!(5))).unwrap_err(),
            "A recipient is not an email address"
        );
        assert!(!is_mail_address("a@.de"));
        assert!(!is_mail_address("a@de."));
        assert!(is_mail_address("a@x.de"));
    }

    /// RFC 5322 §2.1.1 / RFC 2047 §2: header lines fold (nodemailer folds at
    /// 76), encoded words stay ≤ 75 chars, and stored CR/LF cannot start a
    /// new header.
    #[test]
    fn composed_headers_fold_and_cannot_be_injected() {
        let account: MailAccount = serde_json::from_value(json!({
            "id": "a", "label": "a", "address": "me@x.de", "displayName": null,
            "protocol": "imap",
            "incoming": { "host": "h", "port": 993, "security": "tls", "username": "u" },
            "outgoing": null, "enabled": true, "defaultProtectionLevel": null,
            "localNetwork": false, "lastSyncAt": null
        }))
        .unwrap();
        let to: Vec<Value> = (0..50)
            .map(|i| json!({ "name": format!("Recipient Number {i}"), "address": format!("r{i}@example.com") }))
            .collect();
        let refs = (0..120)
            .map(|i| format!("<id{i}@x.de>"))
            .collect::<Vec<_>>()
            .join(" ");
        let draft: MailMessage = serde_json::from_value(json!({
            "id": "d", "accountId": "a", "status": "draft", "fromAddress": null,
            "toAddresses": to, "ccAddresses": [], "replyTo": [],
            "subject": "Über größere Änderungen äöü ÄÖÜ ß für die nächste Woche",
            "snippet": "", "bodyText": "hi", "bodyHtml": null, "date": "2026-01-01T00:00:00.000Z",
            "unread": false, "attachments": [], "protectionLevel": null,
            "messageIdHeader": null,
            "inReplyTo": "<a@x.de>\r\nBcc: victim@evil.example",
            "references": refs, "error": null
        }))
        .unwrap();
        // Further headers (the email channel's) come after Date; a line break cannot inject one.
        let extra = compose_message_with(
            &account,
            &draft,
            &[
                ("Auto-Submitted", "auto-replied"),
                ("X-Test", "a\r\nBcc: victim@evil.example"),
            ],
        );
        let extra = String::from_utf8(extra.raw).unwrap();
        let extra_head = extra.split("\r\n\r\n").next().unwrap();
        assert!(extra_head.contains("\r\nAuto-Submitted: auto-replied\r\n"));
        assert!(!extra_head.split("\r\n").any(|l| l.starts_with("Bcc:")));
        let raw = String::from_utf8(compose_message(&account, &draft).raw).unwrap();
        assert!(!raw.contains("Auto-Submitted"));
        let head = raw.split("\r\n\r\n").next().unwrap();
        for line in head.split("\r\n") {
            assert!(line.len() <= 998, "line over 998: {} bytes", line.len());
            assert!(!line.starts_with("Bcc:"), "injected header: {line}");
            for w in line.split(' ').filter(|w| w.starts_with("=?")) {
                assert!(w.len() <= 75, "encoded word over 75: {w}");
            }
        }
        let to_header: Vec<&str> = head
            .split("\r\n")
            .skip_while(|l| !l.starts_with("To:"))
            .take_while(|l| l.starts_with("To:") || l.starts_with(' '))
            .collect();
        assert!(to_header.len() > 1, "To not folded");
        assert!(
            to_header.iter().all(|l| l.len() <= 78),
            "To fold over 76: {to_header:?}"
        );
        // Unfolding restores every recipient.
        assert!(to_header.join("").contains("r49@example.com"));
    }

    #[test]
    fn reply_subject_is_not_stacked() {
        assert_eq!(reply_subject("Re : x"), "Re : x");
        assert_eq!(reply_subject("AW: x"), "AW: x");
        assert_eq!(reply_subject("  "), "Re: (no subject)");
        assert_eq!(reply_subject("Rex"), "Re: Rex");
    }

    #[test]
    fn sent_mailbox_is_found() {
        assert_eq!(
            sent_mailbox(r#"* LIST (\HasNoChildren \Sent) "/" "Gesendete Elemente""#).as_deref(),
            Some("Gesendete Elemente")
        );
        assert_eq!(sent_mailbox(r#"* LIST (\HasNoChildren) "/" INBOX"#), None);
        assert_eq!(
            sent_mailbox(r"* LIST (\Sent) NIL Sent").as_deref(),
            Some("Sent")
        );
    }
}
