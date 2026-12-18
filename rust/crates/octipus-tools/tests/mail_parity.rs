//! Mail parity: the same calls run through Node's `MailTool` handlers
//! (tests/mail-peer.test.ts, under vitest, with nodemailer and imapflow) and
//! through `octipus_tools::Mail`, each against a fresh fake SMTP + IMAP
//! server (tests/fake-mail.py). Answers (results, errors, the manifest, the
//! store afterwards and the protection levels read) and what the servers
//! received (envelope, SMTP login, the Sent copy's folder and flags, the
//! decoded message) must be equal. `fixtures/mail.json` is Node's side,
//! recorded with `RECORD_MAIL_FIXTURE=1`; it keeps the check alive once src/
//! is gone. The live comparison needs the repository's `node_modules` and
//! `python3`.
//!
//! The repository, vault, channel mailbox and `readLevel` are not native:
//! both sides get the same in-memory stand-in (see the peer's header).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::zombie_processes
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;

use octipus_models::js;
use octipus_tools::mail::{
    MailAccount, MailDraftWrite, MailHost, MailListFilter, MailMessage, SendOutcome,
};
use octipus_tools::permissions::Level;
use octipus_tools::{Mail, ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};

static SERIAL: Mutex<()> = Mutex::new(());
const DRAFT_CLOCK: &str = "2026-11-28T09:00:00.000Z";
const SENT_CLOCK: &str = "2026-11-28T09:30:00.000Z";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mail.json")
}

fn acc(n: u8) -> String {
    format!("a0000000-0000-4000-8000-0000000000{n:02}")
}

fn msg(n: u8) -> String {
    format!("b0000000-0000-4000-8000-0000000000{n:02}")
}

fn created(n: u8) -> String {
    format!("00000000-0000-4000-8000-0000000000{n:02}")
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// The accounts, messages and passwords both sides start from.
fn seed(smtp: u16, imap: u16) -> Value {
    let server = |host: &str, port: u16, user: &str| json!({ "host": host, "port": port, "security": "none", "username": user });
    let local = server("127.0.0.1", imap, "me");
    let out = |host: &str, port: u16| server(host, port, "me-smtp");
    let account = |n: u8, label: &str, outgoing: Value, extra: Value| {
        let mut a = json!({
            "id": acc(n), "userId": "u-1", "workspaceId": null, "label": label,
            "address": "me@octipus.test", "displayName": null, "protocol": "pop3",
            "incoming": local, "outgoing": outgoing, "folder": "INBOX", "enabled": true,
            "defaultProtectionLevel": 2, "localNetwork": true,
            "lastSyncAt": "2026-11-27T08:00:00.000Z", "lastError": null,
        });
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    };
    let ok = out("127.0.0.1", smtp);
    let accounts = vec![
        account(
            1,
            "Work",
            ok.clone(),
            json!({ "protocol": "imap", "displayName": "Jörg Müller" }),
        ),
        account(
            2,
            "Archive",
            Value::Null,
            json!({ "enabled": false, "defaultProtectionLevel": null, "lastSyncAt": null, "lastError": "Login failed" }),
        ),
        account(3, "Channel", ok.clone(), json!({})),
        account(4, "Bad password", ok.clone(), json!({ "protocol": "imap" })),
        account(
            5,
            "Local refused",
            ok.clone(),
            json!({ "localNetwork": false }),
        ),
        account(6, "No password", ok.clone(), json!({})),
        account(7, "Shared password", ok.clone(), json!({})),
        account(8, "Closed port", out("127.0.0.1", 1), json!({})),
        account(9, "Public plain", out("8.8.8.8", 25), json!({})),
        account(
            10,
            "Localhost",
            out("localhost", smtp),
            json!({ "localNetwork": false }),
        ),
        account(11, "Bad host", out("bad host", smtp), json!({})),
        account(12, "Ambiguous", out("0x7f.1", smtp), json!({})),
        account(
            14,
            "IMAP refused",
            ok.clone(),
            json!({ "protocol": "imap", "address": "imap@octipus.test" }),
        ),
        account(
            15,
            "Support",
            ok,
            json!({ "displayName": "Support, Team \"1\"", "address": "support@octipus.test" }),
        ),
    ];
    let a = |address: &str| json!({ "address": address });
    let named = |name: &str, address: &str| json!({ "name": name, "address": address });
    let message = |n: u8, account: u8, status: &str, extra: Value| {
        let mut m = json!({
            "id": msg(n), "accountId": acc(account), "status": status,
            "fromAddress": { "address": "me@octipus.test" }, "toAddresses": [a("ok@example.org")],
            "ccAddresses": [], "replyTo": [], "subject": format!("Message {n}"), "snippet": "",
            "bodyText": format!("Body {n}"), "bodyHtml": null,
            "date": format!("2026-11-{:02}T10:00:00.000Z", n.min(27)), "unread": false,
            "attachments": [], "protectionLevel": null, "messageIdHeader": null,
            "inReplyTo": null, "references": null, "error": null,
        });
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    };
    let many: Vec<Value> = (0..30).map(|i| a(&format!("to{i}@example.org"))).collect();
    let many_cc: Vec<Value> = (0..21).map(|i| a(&format!("cc{i}@example.org"))).collect();
    let messages = vec![
        message(
            1,
            1,
            "received",
            json!({
                "fromAddress": named("Alice Example", "alice@example.org"),
                "toAddresses": [a("me@octipus.test")],
                "ccAddresses": [a("bob@example.org"), named("Me", "ME@octipus.test"), a("alice@example.org"), a("Bob@example.org")],
                "subject": "Quarterly report", "snippet": "Numbers attached",
                "bodyText": "Hi,\nnumbers attached.\n\nAlice", "date": "2026-11-20T10:00:00.000Z",
                "unread": true, "protectionLevel": 3,
                "attachments": [{ "filename": "q3.pdf", "contentType": "application/pdf", "size": 1234 }],
                "messageIdHeader": "<m1@example.org>", "references": "<r0@example.org>",
            }),
        ),
        message(
            2,
            1,
            "received",
            json!({
                "fromAddress": named("Carol", "carol@example.org"),
                "replyTo": [named("Carol Desk", "reply@example.org")],
                "subject": "aw: Lunch", "snippet": "abcdefghij",
                "bodyText": "abcdefghij\n".repeat(2500), "date": "2026-11-21T10:00:00.000Z",
                "protectionLevel": 9, "messageIdHeader": "<m2@example.org>",
            }),
        ),
        message(
            3,
            3,
            "received",
            json!({ "fromAddress": a("someone@example.org"), "subject": "Channel talk" }),
        ),
        message(
            4,
            1,
            "draft",
            json!({
                "ccAddresses": [named("Dana Ö", "dana@example.org")],
                "subject": "Grüße aus Köln", "bodyText": "Hällo Dana,\n.leading dot\nbis bald",
                "date": "2026-11-22T10:00:00.000Z",
            }),
        ),
        message(5, 1, "draft", json!({ "toAddresses": [] })),
        message(6, 2, "draft", json!({})),
        message(7, 1, "sent", json!({})),
        message(
            8,
            1,
            "failed",
            json!({ "toAddresses": [a("reject@example.org")], "error": "old" }),
        ),
        message(9, 4, "draft", json!({})),
        message(10, 5, "draft", json!({})),
        message(11, 6, "draft", json!({})),
        message(
            12,
            7,
            "draft",
            json!({ "bodyText": format!("A long plain line: {}\nshort", "word ".repeat(30)) }),
        ),
        message(13, 8, "draft", json!({})),
        message(14, 9, "draft", json!({})),
        message(15, 3, "draft", json!({})),
        message(
            16,
            1,
            "draft",
            json!({ "toAddresses": many, "ccAddresses": many_cc }),
        ),
        message(
            17,
            1,
            "received",
            json!({ "fromAddress": a("ME@octipus.test"), "subject": "From myself" }),
        ),
        message(18, 10, "draft", json!({})),
        message(19, 11, "draft", json!({})),
        message(20, 12, "draft", json!({})),
        message(
            21,
            1,
            "received",
            json!({
                "fromAddress": named("田中", "tanaka@example.jp"), "subject": "日本語の件名",
                "bodyText": "日本語の本文です", "messageIdHeader": "<m21@example.jp>",
                "references": "<r1@example.jp> <r2@example.jp>", "protectionLevel": 1,
            }),
        ),
        message(
            22,
            14,
            "draft",
            json!({ "fromAddress": a("imap@octipus.test") }),
        ),
        message(
            23,
            15,
            "draft",
            json!({ "subject": "", "bodyText": "", "toAddresses": [named("Ann_Lee 2", "ann@example.org")] }),
        ),
        message(
            25,
            1,
            "received",
            json!({ "fromAddress": a("dup@example.org"), "subject": "Tie", "date": "2026-11-20T10:00:00.000Z", "unread": true }),
        ),
    ];
    let mut passwords = Map::new();
    for n in [1, 3, 5, 8, 9, 10, 11, 12, 14, 15] {
        passwords.insert(format!("mail:{}:outgoing", acc(n)), "secret".into());
    }
    passwords.insert(format!("mail:{}:outgoing", acc(4)), "wrong".into());
    passwords.insert(format!("mail:{}:incoming", acc(7)), "secret".into());
    passwords.insert(format!("mail:{}:incoming", acc(1)), "secret-in".into());
    passwords.insert(format!("mail:{}:incoming", acc(14)), "nope".into());
    json!({ "channel": acc(3), "accounts": accounts, "messages": messages, "passwords": passwords })
}

fn op(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn as_user(mut v: Value, user: &str) -> Value {
    v["user"] = user.into();
    v
}

fn ops() -> Vec<Value> {
    let draft = |args: Value| op("save_mail_draft", args);
    let send = |id: String| op("send_mail_draft", json!({ "id": id }));
    let list = |args: Value| op("list_mail", args);
    let mut v = vec![
        op("#manifest", json!({})),
        op("list_mail_accounts", json!({})),
        as_user(op("list_mail_accounts", json!({})), "u-throw"),
        list(json!({})),
        list(json!({ "status": "all" })),
        list(json!({ "status": "draft", "limit": 3 })),
        list(json!({ "status": "bogus" })),
        list(json!({ "status": "sending" })),
        list(json!({ "unread": true })),
        list(json!({ "unread": "yes" })),
        list(json!({ "query": "ALICE" })),
        list(json!({ "query": "  report " })),
        list(json!({ "query": "%" })),
        list(json!({ "account_id": acc(2), "status": "all" })),
        list(json!({ "account_id": acc(3), "status": "all" })),
        list(json!({ "account_id": "nope" })),
        list(json!({ "status": "all", "limit": 0 })),
        list(json!({ "status": "all", "limit": 2.7 })),
        list(json!({ "status": "all", "limit": "5" })),
        list(json!({ "status": "all", "limit": 1000 })),
        list(json!({ "status": 5 })),
        as_user(list(json!({})), "u-throw"),
        op("read_mail", json!({ "id": msg(1) })),
        op("read_mail", json!({ "id": msg(2) })),
        op("read_mail", json!({ "id": msg(3) })),
        op("read_mail", json!({ "id": "nope" })),
        op("read_mail", json!({})),
        op("read_mail", json!({ "id": 5 })),
        as_user(op("read_mail", json!({ "id": msg(1) })), "u-throw"),
        // Drafts 1..=8 are created in this order.
        draft(json!({ "reply_to": msg(1), "body": "Thanks!\n\n" })),
        draft(json!({ "reply_to": msg(1), "reply_all": true, "body": "All: ok" })),
        draft(json!({ "reply_to": msg(2), "body": 42 })),
        draft(json!({ "reply_to": msg(17), "body": "x" })),
        draft(json!({ "reply_to": msg(4), "body": "x" })),
        draft(json!({ "reply_to": msg(3), "body": "x" })),
        draft(json!({ "reply_to": "nope", "body": "x" })),
        draft(json!({ "reply_to": "", "account_id": acc(1), "to": "a@b.de", "body": "x" })),
        draft(json!({ "reply_to": msg(21), "body": "了解しました" })),
        draft(json!({ "body": "x" })),
        draft(json!({ "account_id": acc(3), "to": "a@b.de", "body": "x" })),
        draft(json!({ "account_id": "nope", "to": "a@b.de", "body": "x" })),
        draft(json!({ "account_id": acc(1), "body": "x" })),
        draft(json!({ "account_id": acc(1), "to": "foo", "body": "x" })),
        draft(json!({ "account_id": acc(1), "to": 5, "body": "x" })),
        draft(json!({ "account_id": acc(1), "to": "\"Q, R\" <q@r.de>", "body": "x" })),
        draft(json!({
            "account_id": acc(1), "to": "Jane Doe <jane@y.de>, a@b.de; A@B.de",
            "cc": [{ "name": "Bob\r\n<b>", "address": "bob@c.de" }, "carol@d.de", { "address": " Dee@e.de ", "name": "  " }],
            "subject": "Hello\r\nWorld  ", "body": "Line1\r\nLine2",
        })),
        draft(json!({ "account_id": acc(1), "to": "x@y.de", "cc": "bad", "body": "x" })),
        draft(
            json!({ "account_id": acc(1), "to": ["ok@example.org"], "subject": 7, "body": { "a": 1 } }),
        ),
        as_user(
            draft(json!({ "account_id": acc(1), "to": "a@b.de", "body": "x" })),
            "u-throw",
        ),
        draft(json!({ "account_id": acc(15), "to": "x@y.de", "body": "" })),
        send(msg(4)),
        send(msg(4)),
    ];
    for n in [
        5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 19, 20, 22, 23, 3, 1,
    ] {
        v.push(send(msg(n)));
    }
    v.push(op("send_mail_draft", json!({ "id": "nope" })));
    for n in [1, 3, 5, 6, 8] {
        v.push(send(created(n)));
    }
    v.push(as_user(send(msg(12)), "u-throw"));
    let mut other_session = op("read_mail", json!({ "id": msg(21) }));
    other_session["session"] = "s2".into();
    v.push(other_session);
    v.push(op("#state", json!({})));
    v
}

// ── The in-memory store, the same as the peer's ────────────────────

#[derive(Default)]
struct Store {
    accounts: Vec<MailAccount>,
    rows: Vec<MailMessage>,
    passwords: Map<String, Value>,
    channel: Option<String>,
    levels: Vec<Value>,
    counter: u8,
}

struct FakeHost(Mutex<Store>);

fn guard(ctx: &ToolContext) -> Result<(), String> {
    if ctx.user_id == "u-throw" {
        return Err("database unavailable".into());
    }
    Ok(())
}

impl FakeHost {
    fn new(seed: &Value) -> Self {
        Self(Mutex::new(Store {
            accounts: serde_json::from_value(seed["accounts"].clone()).unwrap(),
            rows: serde_json::from_value(seed["messages"].clone()).unwrap(),
            passwords: seed["passwords"].as_object().unwrap().clone(),
            channel: seed["channel"].as_str().map(str::to_owned),
            ..Store::default()
        }))
    }

    fn state(&self) -> Value {
        let store = self.0.lock().unwrap();
        let mut rows = store.rows.clone();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        let messages: Vec<Value> = rows
            .iter()
            .map(|m| {
                json!({
                    "id": m.id, "accountId": m.account_id, "status": m.status,
                    "fromAddress": m.from_address, "toAddresses": m.to_addresses,
                    "ccAddresses": m.cc_addresses, "subject": m.subject, "snippet": m.snippet,
                    "bodyText": m.body_text, "date": m.date, "protectionLevel": m.protection_level,
                    "messageIdHeader": m.message_id_header.as_ref().map(|h| {
                        if h.len() > 37 && h.starts_with('<') && is_uuid(&h[1..37]) && h[37..].starts_with('@') {
                            format!("<uuid{}", &h[37..])
                        } else {
                            h.clone()
                        }
                    }),
                    "inReplyTo": m.in_reply_to, "references": m.references, "error": m.error,
                })
            })
            .collect();
        json!({ "messages": messages, "levels": store.levels })
    }
}

impl MailHost for FakeHost {
    async fn accounts(&self, ctx: &ToolContext) -> Result<Vec<MailAccount>, String> {
        guard(ctx)?;
        let mut a = self.0.lock().unwrap().accounts.clone();
        a.sort_by(|x, y| x.label.cmp(&y.label));
        Ok(a)
    }

    async fn account(&self, ctx: &ToolContext, id: &str) -> Result<Option<MailAccount>, String> {
        guard(ctx)?;
        let store = self.0.lock().unwrap();
        Ok(is_uuid(id)
            .then(|| store.accounts.iter().find(|a| a.id == id).cloned())
            .flatten())
    }

    async fn list(&self, ctx: &ToolContext, f: MailListFilter) -> Result<Vec<MailMessage>, String> {
        guard(ctx)?;
        if f.account_id.as_deref().is_some_and(|id| !is_uuid(id)) {
            return Ok(Vec::new());
        }
        let q = f.q.as_deref().map(|q| js::trim(q).to_lowercase());
        let q = q.filter(|q| !q.is_empty());
        let mut rows: Vec<MailMessage> = self
            .0
            .lock()
            .unwrap()
            .rows
            .iter()
            .filter(|m| f.account_id.as_ref().is_none_or(|id| &m.account_id == id))
            .filter(|m| f.status.as_ref().is_none_or(|s| &m.status == s))
            .filter(|m| !f.unread || m.unread)
            .filter(|m| {
                q.as_ref().is_none_or(|q| {
                    let from = m.from_address.as_ref();
                    [
                        Some(m.subject.as_str()),
                        Some(m.snippet.as_str()),
                        from.map(|a| a.address.as_str()),
                        from.and_then(|a| a.name.as_ref().and_then(|n| n.as_deref())),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|v| v.to_lowercase().contains(q.as_str()))
                })
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.id.cmp(&a.id)));
        rows.truncate(usize::try_from(f.limit.clamp(1, 200)).unwrap());
        Ok(rows)
    }

    async fn message(&self, ctx: &ToolContext, id: &str) -> Result<Option<MailMessage>, String> {
        guard(ctx)?;
        let store = self.0.lock().unwrap();
        Ok(is_uuid(id)
            .then(|| store.rows.iter().find(|m| m.id == id).cloned())
            .flatten())
    }

    async fn create_draft(
        &self,
        ctx: &ToolContext,
        account: &MailAccount,
        data: MailDraftWrite,
        protection_level: Option<Option<i64>>,
    ) -> Result<MailMessage, String> {
        guard(ctx)?;
        let mut store = self.0.lock().unwrap();
        if !store.accounts.iter().any(|a| a.id == account.id) {
            return Err("Mail account not found".into());
        }
        store.counter += 1;
        let snippet: String = data
            .body_text
            .split(js::js_space)
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let row = MailMessage {
            id: created(store.counter),
            account_id: account.id.clone(),
            status: "draft".into(),
            from_address: Some(octipus_tools::mail::MailAddress {
                name: account
                    .display_name
                    .clone()
                    .filter(|n| !n.is_empty())
                    .map(Some),
                address: account.address.clone(),
            }),
            to_addresses: data.to_addresses,
            cc_addresses: data.cc_addresses,
            reply_to: Vec::new(),
            subject: data.subject,
            snippet: snippet[..js::utf16_to_byte(&snippet, 200)].to_owned(),
            body_text: data.body_text,
            body_html: None,
            date: DRAFT_CLOCK.into(),
            unread: false,
            attachments: Vec::new(),
            protection_level: protection_level.unwrap_or(account.default_protection_level),
            message_id_header: None,
            in_reply_to: data.in_reply_to,
            references: data.references,
            error: None,
        };
        store.rows.push(row.clone());
        Ok(row)
    }

    async fn claim_for_send(
        &self,
        ctx: &ToolContext,
        id: &str,
        e: &MailMessage,
    ) -> Result<Option<MailMessage>, String> {
        guard(ctx)?;
        if !is_uuid(id) {
            return Ok(None);
        }
        let mut store = self.0.lock().unwrap();
        let Some(row) = store
            .rows
            .iter_mut()
            .find(|m| m.id == id && (m.status == "draft" || m.status == "failed"))
        else {
            return Ok(None);
        };
        let same = row.to_addresses == e.to_addresses
            && row.cc_addresses == e.cc_addresses
            && row.subject == e.subject
            && row.body_text == e.body_text
            && row.body_html == e.body_html
            && row.in_reply_to == e.in_reply_to
            && row.references == e.references;
        if !same {
            return Ok(None);
        }
        row.status = "sending".into();
        row.error = None;
        Ok(Some(row.clone()))
    }

    async fn finish_send(&self, id: &str, outcome: SendOutcome) -> Result<(), String> {
        let mut store = self.0.lock().unwrap();
        if let Some(row) = store
            .rows
            .iter_mut()
            .find(|m| m.id == id && m.status == "sending")
        {
            match outcome {
                SendOutcome::Sent { message_id_header } => {
                    row.status = "sent".into();
                    row.message_id_header = Some(message_id_header);
                    row.date = SENT_CLOCK.into();
                    row.error = None;
                }
                SendOutcome::Failed { error } => {
                    row.status = "failed".into();
                    row.error = Some(error[..js::utf16_to_byte(&error, 500)].to_owned());
                }
            }
        }
        Ok(())
    }

    async fn password(&self, account_id: &str, side: &str) -> Result<Option<String>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .passwords
            .get(&format!("mail:{account_id}:{side}"))
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64> {
        self.0
            .lock()
            .unwrap()
            .levels
            .push(json!([session_id, level]));
        Some(level.filter(|l| (1..=4).contains(l)).unwrap_or(4))
    }

    fn channel_account_id(&self) -> Option<String> {
        self.0.lock().unwrap().channel.clone()
    }
}

// ── Running both sides ─────────────────────────────────────────────

struct Fake {
    child: Child,
    smtp: u16,
    imap: u16,
    log: PathBuf,
}

impl Fake {
    fn start(d: &Path, side: &str) -> Self {
        let port_file = d.join(format!("{side}-ports"));
        let log = d.join(format!("{side}-mail.jsonl"));
        let child = Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-mail.py"))
            .arg(&port_file)
            .arg(&log)
            .spawn()
            .expect("python3 is required for the fake mail servers");
        for _ in 0..200 {
            if let Ok(ports) = std::fs::read_to_string(&port_file)
                && let Some((s, i)) = ports.split_once(' ')
            {
                return Self {
                    child,
                    smtp: s.parse().unwrap(),
                    imap: i.parse().unwrap(),
                    log,
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("fake mail servers did not start");
    }

    /// What the servers received, sorted: Sent copies arrive after the answers.
    fn received(&self) -> Value {
        let mut lines: Vec<String> = std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        lines.sort();
        lines
            .iter()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn node(d: &Path, ops: &[Value]) -> (Value, Value) {
    let fake = Fake::start(d, "node");
    let root = node_reference();
    let ops_file = d.join("ops.json");
    let seed_file = d.join("node-seed.json");
    let out_file = d.join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    std::fs::write(&seed_file, seed(fake.smtp, fake.imap).to_string()).unwrap();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/mail.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", d.join("home"))
        .env("TMPDIR", "/tmp")
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", d.join("ws"))
        .env("MAIL_OPS", &ops_file)
        .env("MAIL_SEED", &seed_file)
        .env("MAIL_OUT", &out_file)
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .expect("the repository's node_modules (vitest) is required");
    assert!(
        out.status.success(),
        "mail peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    let received = fake.received();
    drop(fake);
    (js::normalize(answers), received)
}

fn manifest(group: &Mail<Shared>) -> Value {
    let permissions: Vec<Value> = group
        .permissions()
        .iter()
        .map(|p| {
            let level = match p.default_level {
                Level::Allow => "ALLOW",
                Level::Ask => "ASK",
                Level::Deny => "DENY",
            };
            let mut v =
                json!({ "action": p.action, "description": p.description, "defaultLevel": level });
            if p.dangerous {
                v["dangerous"] = true.into();
            }
            v
        })
        .collect();
    let handlers: Vec<Value> = group
        .handlers()
        .iter()
        .map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action }))
        .collect();
    json!({ "permissions": permissions, "handlers": handlers })
}

fn answer(group: &Mail<Shared>, host_state: &dyn Fn() -> Value, op: &Value) -> Value {
    let tool = op["tool"].as_str().unwrap();
    if tool == "#manifest" {
        return manifest(group);
    }
    if tool == "#state" {
        return host_state();
    }
    let args = op["args"].as_object().cloned().unwrap();
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: op["user"].as_str().unwrap_or("u-1").into(),
        session_id: op["session"].as_str().unwrap_or("s1").into(),
        role: "general".into(),
        ..ToolContext::default()
    };
    let mut a = Map::new();
    if let Some(h) = group.handlers().iter().find(|h| h.name == tool) {
        a.insert("action".into(), h.permission_action.into());
    }
    match call(group, tool, &args, &ctx) {
        Ok(r) => a.insert("result".into(), r),
        Err(ToolError::NotExecuted(m)) => a.insert("notExecuted".into(), m.into()),
        Err(ToolError::Failed(m)) => a.insert("error".into(), m.into()),
    };
    Value::Object(a)
}

/// The store lives in the group; `#state` reads it through this shared one.
struct Shared(std::sync::Arc<FakeHost>);

impl MailHost for Shared {
    async fn accounts(&self, ctx: &ToolContext) -> Result<Vec<MailAccount>, String> {
        self.0.accounts(ctx).await
    }
    async fn account(&self, ctx: &ToolContext, id: &str) -> Result<Option<MailAccount>, String> {
        self.0.account(ctx, id).await
    }
    async fn list(&self, ctx: &ToolContext, f: MailListFilter) -> Result<Vec<MailMessage>, String> {
        self.0.list(ctx, f).await
    }
    async fn message(&self, ctx: &ToolContext, id: &str) -> Result<Option<MailMessage>, String> {
        self.0.message(ctx, id).await
    }
    async fn create_draft(
        &self,
        ctx: &ToolContext,
        account: &MailAccount,
        data: MailDraftWrite,
        level: Option<Option<i64>>,
    ) -> Result<MailMessage, String> {
        self.0.create_draft(ctx, account, data, level).await
    }
    async fn claim_for_send(
        &self,
        ctx: &ToolContext,
        id: &str,
        e: &MailMessage,
    ) -> Result<Option<MailMessage>, String> {
        self.0.claim_for_send(ctx, id, e).await
    }
    async fn finish_send(&self, id: &str, outcome: SendOutcome) -> Result<(), String> {
        self.0.finish_send(id, outcome).await
    }
    async fn password(&self, account_id: &str, side: &str) -> Result<Option<String>, String> {
        self.0.password(account_id, side).await
    }
    fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64> {
        self.0.read_level(session_id, level)
    }
    fn channel_account_id(&self) -> Option<String> {
        self.0.channel_account_id()
    }
}

fn rust(d: &Path, ops: &[Value]) -> (Value, Value) {
    let fake = Fake::start(d, "rust");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let host = std::sync::Arc::new(FakeHost::new(&seed(fake.smtp, fake.imap)));
    let shared = std::sync::Arc::clone(&host);
    let group = Mail::new(Shared(shared));
    // ponytail: Mail is generic over the host, so the test wraps an Arc to read the store back.
    let state = || host.state();
    let answers: Vec<Value> = ops.iter().map(|op| answer(&group, &state, op)).collect();
    // The Sent copies go out after the answers, as in Node.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let received = fake.received();
    drop(fake);
    (js::normalize(Value::Array(answers)), received)
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/mail.json (record with RECORD_MAIL_FIXTURE=1)"),
    )
    .unwrap()
}

fn assert_side(ops: &[Value], want: &Value, got: &(Value, Value), what: &str) {
    let (answers, received) = got;
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            answers[i], want["answers"][i],
            "op {i} differs from {what}: {op}"
        );
    }
    let want_received = want["received"].as_array().unwrap();
    let got_received = received.as_array().unwrap();
    for (i, (g, w)) in got_received.iter().zip(want_received).enumerate() {
        assert_eq!(g, w, "mail server entry {i} differs from {what}");
    }
    assert_eq!(
        got_received.len(),
        want_received.len(),
        "mail server entry counts differ from {what}"
    );
}

/// Node and Rust give equal answers, store states and server receipts;
/// Node's side is still the fixture.
#[test]
fn rust_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let d = tempfile::tempdir().unwrap();
    let ops = ops();
    let rust_side = rust(d.path(), &ops);
    let fixture = if node_reference().join("node_modules/.bin/vitest").exists()
        && node_reference().join("src/tools/mail/index.ts").exists()
    {
        let (answers, received) = node(d.path(), &ops);
        let live = json!({ "answers": answers, "received": received });
        if std::env::var_os("RECORD_MAIL_FIXTURE").is_some() {
            std::fs::write(
                fixture(),
                serde_json::to_string_pretty(&live).unwrap() + "\n",
            )
            .unwrap();
        }
        assert_eq!(live, recorded(), "the recorded fixture is stale");
        live
    } else {
        recorded()
    };
    assert_side(&ops, &fixture, &rust_side, "Node");
}

/// UTF-16 limits must preserve complete code points at exact boundaries.
#[test]
fn recipient_and_text_boundaries() {
    use octipus_tools::mail::{clean_body, clean_subject, is_mail_address, parse_recipients};

    let address = format!("{}@example.org", "a".repeat(308));
    assert!(is_mail_address(&address));
    assert!(!is_mail_address(&format!("a{address}")));
    for invalid in ["a@b", "@example.org", "a@@example.org", "a\r\n@example.org"] {
        assert!(!is_mail_address(invalid), "{invalid:?}");
    }
    for invalid in [json!(false), json!(42), json!({"address": null})] {
        assert_eq!(
            parse_recipients(Some(&invalid)).unwrap_err(),
            "A recipient is not an email address"
        );
    }
    assert!(parse_recipients(None).unwrap().is_empty());
    let recipients = parse_recipients(Some(&json!([
        {"name": "A\r\nB <C>", "address": "person@example.org"},
        "PERSON@example.org"
    ])))
    .unwrap();
    assert_eq!(recipients.len(), 1);
    assert_eq!(
        recipients[0].name.as_ref().and_then(|n| n.as_deref()),
        Some("A B  C")
    );

    let subject = format!("{}😀z", "s".repeat(498));
    assert_eq!(
        clean_subject(Some(&json!(subject))),
        format!("{}😀", "s".repeat(498))
    );
    let body = format!("{}😀z", "b".repeat(99_998));
    assert_eq!(
        clean_body(Some(&json!(body))),
        format!("{}😀", "b".repeat(99_998))
    );
    assert_eq!(clean_body(Some(&json!("a\r\nb\nc"))), "a\nb\nc");
    assert_eq!(clean_subject(Some(&json!(null))), "");
}

/// Literal hosts exercise policy without DNS or any external connection.
#[tokio::test]
async fn literal_host_policy_boundaries() {
    use octipus_tools::mail::pin_mail_host;

    for host in ["127.0.0.1", "[::1]", "10.0.0.1", "192.168.1.1"] {
        let pinned = pin_mail_host(host, "none", true).await.unwrap();
        assert!(pinned.local);
        assert!(pinned.servername.is_none());
        assert_eq!(
            pin_mail_host(host, "tls", false).await.unwrap_err(),
            format!("{host} is on the local network; only an admin can set up a mailbox there")
        );
    }
    for host in ["8.8.8.8", "[2606:4700:4700::1111]"] {
        for security in ["tls", "starttls"] {
            assert!(!pin_mail_host(host, security, false).await.unwrap().local);
        }
        assert_eq!(
            pin_mail_host(host, "none", true).await.unwrap_err(),
            format!("An unencrypted connection to {host} is refused; use TLS or STARTTLS")
        );
    }
    for host in ["", "bad host", "https://example.org"] {
        assert_eq!(
            pin_mail_host(host, "tls", true).await.unwrap_err(),
            "The host name is not valid"
        );
    }
    assert_eq!(
        pin_mail_host("2130706433", "tls", true).await.unwrap_err(),
        "Ambiguous IP address: 2130706433"
    );
}

/// Boundary drafts, invalid arguments and send side effects match the live peer.
#[test]
fn draft_and_send_boundaries_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let d = tempfile::tempdir().unwrap();
    let mut ops = Vec::new();
    for count in [50, 51] {
        let recipients: Vec<String> = (0..count).map(|i| format!("r{i}@example.org")).collect();
        ops.push(op(
            "save_mail_draft",
            json!({
                "account_id": acc(1), "to": recipients,
                "subject": "Boundary\r\nBcc: injected@example.org", "body": ".first\r\nlast",
            }),
        ));
        ops.push(op(
            "send_mail_draft",
            json!({"id": created(if count == 50 { 1 } else { 2 })}),
        ));
    }
    // A rejected send remains unsent on retry; an accepted send cannot repeat.
    ops.push(op("send_mail_draft", json!({"id": created(1)})));
    ops.push(op("send_mail_draft", json!({"id": created(2)})));
    for invalid in [Value::Null, json!(0), json!([]), json!({})] {
        ops.push(op("read_mail", json!({"id": invalid})));
    }
    for limit in [
        json!(-1),
        json!(0),
        json!(1.9),
        json!(1e12),
        json!("5"),
        Value::Null,
    ] {
        ops.push(op("list_mail", json!({"status": "all", "limit": limit})));
    }
    ops.push(op(
        "save_mail_draft",
        json!({
            "account_id": acc(1), "to": "one@example.org", "cc": [false], "body": "x"
        }),
    ));
    ops.push(op("save_mail_draft", json!({
        "account_id": acc(1), "to": "one@example.org", "subject": format!("{}😀z", "s".repeat(498)),
        "body": format!("{}😀z", "b".repeat(99_998))
    })));
    ops.push(op("read_mail", json!({"id": created(3)})));
    ops.push(op("#state", json!({})));
    let got = rust(d.path(), &ops);
    let (answers, received) = node(d.path(), &ops);
    assert_side(
        &ops,
        &json!({"answers": answers, "received": received}),
        &got,
        "live Node boundary cases",
    );
    assert_eq!(got.0[1]["result"]["sent"], true);
    assert_eq!(
        got.0[3]["error"],
        "Not sent: A message can have at most 50 recipients"
    );
    assert!(got.0[4]["error"].as_str().unwrap().starts_with("Not sent:"));
    assert_eq!(got.0[5]["error"], got.0[3]["error"]);
    assert_eq!(
        got.1.as_array().unwrap().len(),
        2,
        "exactly one SMTP send and one Sent copy"
    );
}

/// Like nodemailer, a send goes out to the accepted recipients when the
/// server rejects only some; it fails only when every recipient is rejected.
#[test]
fn partial_recipient_rejection_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let d = tempfile::tempdir().unwrap();
    let mut ops = Vec::new();
    let cases = [
        json!({ "to": "ok@example.org, reject@example.org" }),
        json!({ "to": "reject@example.org", "cc": "ok@example.org" }),
        json!({ "to": "ok@example.org, defer@example.org" }),
        json!({ "to": "reject1@example.org, reject2@example.org" }),
        json!({ "to": "defer@example.org, reject@example.org" }),
        json!({ "to": "reject@example.org, defer@example.org" }),
    ];
    for (i, case) in cases.iter().enumerate() {
        let mut args = json!({ "account_id": acc(1), "body": "x" });
        for (k, v) in case.as_object().unwrap() {
            args[k] = v.clone();
        }
        ops.push(op("save_mail_draft", args));
        ops.push(op(
            "send_mail_draft",
            json!({ "id": created(u8::try_from(i + 1).unwrap()) }),
        ));
    }
    ops.push(op("#state", json!({})));
    let got = rust(d.path(), &ops);
    let (answers, received) = node(d.path(), &ops);
    assert_side(
        &ops,
        &json!({"answers": answers, "received": received}),
        &got,
        "live Node partial rejection",
    );
    for i in 0..3 {
        assert_eq!(got.0[2 * i + 1]["result"]["sent"], true, "case {i}");
    }
    let smtp: Vec<&Value> = got
        .1
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "smtp")
        .collect();
    assert_eq!(smtp.len(), 3, "only the partly accepted sends reach DATA");
    for r in smtp {
        assert_eq!(r["to"], json!(["ok@example.org"]));
    }
    // All rejected: the first 4xx wins over any 5xx, else the last reply.
    assert!(got.0[7]["error"].as_str().unwrap().contains("550 5.1.1"));
    for i in [9, 11] {
        assert!(got.0[i]["error"].as_str().unwrap().contains("451 4.3.0"));
    }
}

/// Recipient ordering, Cc rejection and retries must preserve Node's delivery contract.
#[test]
fn recipient_order_limit_and_retry_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let d = tempfile::tempdir().unwrap();
    let mut ops = Vec::new();
    let mut limit: Vec<String> = (0..49).map(|i| format!("reject{i}@example.org")).collect();
    limit.push("ok@example.org".into());
    let cases = [
        json!({"to": "reject@example.org, defer@example.org, ok@example.org"}),
        json!({"to": "ok@example.org", "cc": "reject@example.org, defer@example.org"}),
        json!({"to": "ok@example.org, ok@example.org", "cc": "ok@example.org"}),
        json!({"to": limit}),
        json!({"to": "defer1@example.org, defer2@example.org"}),
        json!({"to": "reject@example.org", "cc": "defer@example.org"}),
    ];
    for (i, case) in cases.iter().enumerate() {
        let mut args = json!({"account_id": acc(1), "body": "retry boundary"});
        for (k, v) in case.as_object().unwrap() {
            args[k] = v.clone();
        }
        ops.push(op("save_mail_draft", args));
        let id = created(u8::try_from(i + 1).unwrap());
        ops.push(op("send_mail_draft", json!({"id": id})));
        ops.push(op("send_mail_draft", json!({"id": id})));
    }
    ops.push(op("#state", json!({})));
    let got = rust(d.path(), &ops);
    let (answers, received) = node(d.path(), &ops);
    assert_side(
        &ops,
        &json!({"answers": answers, "received": received}),
        &got,
        "live Node recipient ordering and retry",
    );
    for i in 0..4 {
        assert_eq!(got.0[3 * i + 1]["result"]["sent"], true, "case {i}");
        assert!(
            got.0[3 * i + 2]["error"]
                .as_str()
                .unwrap()
                .starts_with("Not sent:")
        );
    }
    for i in 4..6 {
        let error = &got.0[3 * i + 1]["error"];
        assert!(error.as_str().unwrap().contains("451 4.3.0"));
        assert_eq!(&got.0[3 * i + 2]["error"], error);
    }
    let smtp: Vec<&Value> = got
        .1
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "smtp")
        .collect();
    assert_eq!(smtp.len(), 4, "retry cannot duplicate accepted deliveries");
    for receipt in smtp {
        assert_eq!(receipt["to"], json!(["ok@example.org"]));
    }
}

/// Keep the recorded oracle non-degenerate across future fixture refreshes.
#[test]
fn fixture_retains_send_failure_and_receipt_evidence() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fixture = recorded();
    let answers = fixture["answers"].as_array().unwrap();
    assert_eq!(answers.len(), ops().len());
    let rows = answers.last().unwrap()["messages"].as_array().unwrap();
    let row = |n| rows.iter().find(|row| row["id"] == msg(n)).unwrap();
    // Validation before claiming a draft must leave it editable.
    for n in [5, 6, 15, 16] {
        assert_eq!(row(n)["status"], "draft");
    }
    // Transport and credential failures after claiming must be retryable.
    for n in [8, 9, 10, 11, 13, 14, 18, 19, 20] {
        assert_eq!(row(n)["status"], "failed");
        assert!(!row(n)["error"].as_str().unwrap().is_empty());
    }
    assert_eq!(
        row(8)["error"],
        "550 5.1.1 Recipient address rejected: User unknown"
    );
    assert_eq!(
        row(9)["error"],
        "535 5.7.8 Authentication credentials invalid"
    );
    for n in [4, 12, 22, 23] {
        assert_eq!(row(n)["status"], "sent");
        assert_eq!(row(n)["error"], Value::Null);
    }
    let receipts = fixture["received"].as_array().unwrap();
    assert_eq!(receipts.iter().filter(|r| r["kind"] == "smtp").count(), 9);
    assert_eq!(
        receipts
            .iter()
            .filter(|r| r["kind"] == "imap-append")
            .count(),
        5
    );
}

/// Manual performance evidence without a timing threshold that can flake in CI.
#[test]
#[ignore = "manual mail draft parser benchmark; no wall-clock assertion"]
fn benchmark_mail_draft_parsing() {
    use octipus_tools::mail::{clean_body, parse_recipients};
    let recipients = json!(
        (0..50)
            .map(|i| format!("Person {i} <r{i}@example.org>"))
            .collect::<Vec<_>>()
    );
    let body = json!("line\r\n".repeat(20_000));
    let start = std::time::Instant::now();
    for _ in 0..100 {
        assert_eq!(
            std::hint::black_box(parse_recipients(Some(&recipients)).unwrap()).len(),
            50
        );
        assert_eq!(std::hint::black_box(clean_body(Some(&body))).len(), 100_000);
    }
    eprintln!(
        "mail draft parser: 100 x 50 recipients + 100000-char body in {:?}",
        start.elapsed()
    );
}
