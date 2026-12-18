//! Mail tool parity on the database: the same calls run through Node's
//! `MailTool` handlers (tests/mail-db-peer.test.ts over the real scoped mail
//! repository, vault, `readLevel` and config) and through
//! [`octipus_tools::Mail`] over [`PgMail`], each against its own copy of one
//! migrated and seeded database and its own fake SMTP + IMAP server
//! (tests/fake-mail.py). Answers, the `mail_messages` rows (new ids numbered
//! by insertion, fresh times and Message-ID uuids masked), the sessions'
//! `protection_level` and what the mail servers received must be equal.
//!
//! `fixtures/mail-db.json` is Node's result, recorded with
//! `RECORD_MAIL_DB_FIXTURE=1`, so the check outlives src/.
//!
//! Needs Docker (label `octipus-rust-test=1`, removed on drop) and
//! `python3`; the live comparison also needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::zombie_processes
)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;

use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use octipus_tools::environment::SpaceRun;
use octipus_tools::mail::{MailHost, MailListFilter, PgMail, SendOutcome};
use octipus_tools::session_level::SessionLevels;
use octipus_tools::{Mail, ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const MASTER_KEY: &str = "test-only-master-key-0123456789abcdef";
const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const U3: &str = "33333333-3333-4333-8333-333333333333";
const U4: &str = "44444444-4444-4444-8444-444444444444";
const W1: &str = "77777777-7777-4777-8777-777777777771";
const WS: &str = "77777777-7777-4777-8777-777777777773";
const S1: &str = "55555555-5555-4555-8555-555555555551";
const S2: &str = "55555555-5555-4555-8555-555555555552";
const S3: &str = "55555555-5555-4555-8555-555555555553";

fn acc(n: u8) -> String {
    format!("a0000000-0000-4000-8000-0000000000{n:02}")
}

fn msg(n: u8) -> String {
    format!("b0000000-0000-4000-8000-0000000000{n:02}")
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mail-db.json")
}

/// U1 owns W1, W2 (personal) and the space WS, where U2 edits, U3 views and
/// U4 is a guest. A4 and its messages are the space's mailbox; A5 is the
/// email channel's; A3 is U2's own. Every seeded time lies in 2020.
fn seed(smtp: u16, imap: u16) -> String {
    let local = |port: u16, user: &str| {
        json!({ "host": "127.0.0.1", "port": port, "security": "none", "username": user })
            .to_string()
    };
    let (inc, out) = (local(imap, "me"), local(smtp, "me-smtp"));
    let a = |n: u8,
             user: &str,
             ws: &str,
             label: &str,
             address: &str,
             display: &str,
             protocol: &str,
             outgoing: bool,
             level: &str| {
        format!(
            "('{}', '{user}', {ws}, '{label}', '{address}', {display}, '{protocol}', '{inc}', {}, true, {level}, '2020-11-27 08:00:00.123456+00', NULL)",
            acc(n),
            if outgoing {
                format!("'{out}'")
            } else {
                "NULL".into()
            }
        )
    };
    let accounts = [
        a(
            1,
            U1,
            "NULL",
            "Work",
            "me@octipus.test",
            "'Jörg Müller'",
            "imap",
            true,
            "2",
        ),
        a(
            2,
            U1,
            "'77777777-7777-4777-8777-777777777772'",
            "Second",
            "me2@octipus.test",
            "NULL",
            "pop3",
            false,
            "NULL",
        ),
        a(
            3,
            U2,
            "NULL",
            "Other user",
            "u2@octipus.test",
            "NULL",
            "pop3",
            true,
            "NULL",
        ),
        a(
            4,
            U1,
            &format!("'{WS}'"),
            "Info",
            "info@octipus.test",
            "''",
            "pop3",
            true,
            "1",
        ),
        a(
            5,
            U1,
            "NULL",
            "Channel",
            "bot@octipus.test",
            "NULL",
            "pop3",
            true,
            "NULL",
        ),
        a(
            6,
            U1,
            &format!("'{W1}'"),
            "Zeta",
            "zeta@octipus.test",
            "'Zeta \"Z\"'",
            "pop3",
            true,
            "3",
        ),
    ]
    .join(",\n  ");
    let m = |n: u8, account: u8, user: &str, ws: &str, status: &str, cols: &str| {
        let v: Map<String, Value> = serde_json::from_str(cols).unwrap();
        let get = |k: &str, d: Value| v.get(k).cloned().unwrap_or(d);
        let text = |x: Value| match x {
            Value::Null => "NULL".to_owned(),
            Value::String(s) => format!("'{}'", s.replace('\'', "''")),
            other => format!("'{}'", other.to_string().replace('\'', "''")),
        };
        let row = format!(
            "('{}', '{}', '{user}', {ws}, '{status}', {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, '2020-11-{:02} 10:00:00.5+00', '2020-01-01 00:00:00+00')",
            msg(n),
            acc(account),
            text(get("from", json!({ "address": "me@octipus.test" }))),
            text(get("to", json!([{ "address": "ok@example.org" }]))),
            text(get("cc", json!([]))),
            text(get("subject", json!(format!("Message {n}")))),
            text(get("snippet", json!(""))),
            text(get("body", json!(format!("Body {n}")))),
            get("unread", json!(false)),
            text(get("level", Value::Null)),
            text(get("mid", Value::Null)),
            text(get("references", Value::Null)),
            text(get("error", Value::Null)),
            text(get("attachments", json!([]))),
            get("day", json!(n)).as_u64().unwrap(),
        );
        row
    };
    let ws = format!("'{WS}'");
    let messages = [
        m(1, 1, U1, "NULL", "received", r#"{"from": {"name": "Alice Example", "address": "alice@example.org"},
            "to": [{"address": "me@octipus.test"}], "cc": [{"address": "bob@example.org"}, {"name": "Me", "address": "ME@octipus.test"}],
            "subject": "Quarterly 50% report", "snippet": "Numbers attached", "body": "Hi,\nnumbers attached.\n\nAlice",
            "unread": true, "level": 3, "mid": "<m1@example.org>", "references": "<r0@example.org>", "day": 20,
            "attachments": [{"filename": "q3.pdf", "contentType": "application/pdf", "size": 1234}]}"#),
        m(2, 2, U1, "'77777777-7777-4777-8777-777777777772'", "received", r#"{"subject": "a_c second", "day": 21}"#),
        m(3, 3, U2, "NULL", "received", r#"{"subject": "Not yours"}"#),
        m(4, 4, U1, &ws, "received", r#"{"from": {"name": "Kunde", "address": "kunde@example.org"}, "subject": "Space hello",
            "level": 1, "mid": "<m4@example.org>"}"#),
        m(5, 1, U1, "NULL", "draft", r#"{"cc": [{"name": "Dana Ö", "address": "dana@example.org"}], "subject": "Grüße aus Köln",
            "body": "Hällo Dana,\n.leading dot\nbis bald", "day": 22}"#),
        m(6, 4, U1, &ws, "draft", r#"{"subject": "Space draft"}"#),
        m(7, 1, U1, "NULL", "draft", r#"{"to": [{"name": null, "address": "nn@example.org"}], "subject": "Null name"}"#),
        m(8, 6, U1, &format!("'{W1}'"), "failed", r#"{"to": [{"address": "reject@example.org"}], "error": "old"}"#),
        m(9, 1, U1, "NULL", "received", r#"{"from": {"address": "dup@example.org"}, "subject": "Tie", "day": 20, "unread": true}"#),
        m(10, 5, U1, "NULL", "received", r#"{"subject": "Channel talk"}"#),
        m(11, 4, U1, &ws, "draft", r#"{"subject": "Second space draft"}"#),
        m(12, 1, U1, "NULL", "received", r#"{"subject": "abc", "snippet": "100 percent"}"#),
    ]
    .join(",\n  ");
    format!(
        r#"
INSERT INTO users (id, username, preferences) VALUES
  ('{U1}', 'u1', '{{}}'), ('{U2}', 'u2', '{{}}'), ('{U3}', 'u3', '{{}}'), ('{U4}', 'u4', '{{}}');
INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
  ('{W1}', '{U1}', 'personal', 'P1', 'p1', '/w/p1'),
  ('77777777-7777-4777-8777-777777777772', '{U1}', 'personal', 'P2', 'p2', '/w/p2'),
  ('{WS}', NULL, 'shared', 'S', 's', '/w/s');
INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES
  ('{WS}', '{U1}', 'owner', NULL), ('{WS}', '{U2}', 'editor', NULL), ('{WS}', '{U3}', 'viewer', NULL),
  ('{WS}', '{U4}', 'guest', '{{"rooms": [], "folders": []}}');
INSERT INTO sessions (id, user_id, channel_type, channel_id, protection_level) VALUES
  ('{S1}', '{U1}', 'webchat', 'c1', NULL), ('{S2}', '{U3}', 'webchat', 'c2', 2), ('{S3}', '{U2}', 'webchat', 'c3', NULL);
INSERT INTO mail_accounts (id, user_id, workspace_id, label, address, display_name, protocol, incoming, outgoing,
    local_network, default_protection_level, last_sync_at, last_error) VALUES
  {accounts};
INSERT INTO mail_messages (id, account_id, user_id, workspace_id, status, from_address, to_addresses, cc_addresses,
    subject, snippet, body_text, unread, protection_level, message_id_header, "references", error, attachments,
    date, created_at) VALUES
  {messages};
"#
    )
}

/// The vault's system secrets `mail:<id>:<side>`, sealed as Node seals them.
const PASSWORDS: &[(u8, &str, &str)] = &[
    (1, "outgoing", "secret"),
    (1, "incoming", "secret-in"),
    (3, "outgoing", "secret"),
    (4, "outgoing", "secret"),
    (5, "outgoing", "secret"),
    // Zeta has no outgoing password: the incoming one, on the same host.
    (6, "incoming", "secret"),
];

fn system_row() -> VaultKeyRow<'static> {
    VaultKeyRow {
        scope: "system",
        user_id: "system",
        workspace_id: None,
    }
}

async fn seal_passwords(db: &PgPool) {
    let keys = VaultKeys::new(MASTER_KEY).unwrap();
    for (n, side, value) in PASSWORDS {
        let ct = keys.seal_for_row(system_row(), value).unwrap();
        sqlx::query(
            "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv,
                encryption_auth_tag, key_version, is_active)
             VALUES ('system', 'system', $1, 'password', $2, $3, $4, $5, true)",
        )
        .bind(format!("mail:{}:{side}", acc(*n)))
        .bind(ct.encrypted_value)
        .bind(ct.encryption_iv)
        .bind(ct.encryption_auth_tag)
        .bind(ct.key_version)
        .execute(db)
        .await
        .unwrap();
    }
}

#[derive(Clone, Copy)]
enum Who {
    Personal(&'static str, Option<&'static str>),
    Space(&'static str, &'static str),
}

fn op(who: Who, session: &str, tool: &str, args: Value) -> Value {
    match who {
        Who::Personal(user, ws) => {
            json!({ "user": user, "session": session, "workspace": ws, "tool": tool, "args": args })
        }
        Who::Space(user, role) => {
            let mut space = json!({ "workspaceId": WS, "role": role });
            if role == "guest" {
                space["scope"] = json!({ "rooms": [], "folders": [] });
            }
            json!({ "user": user, "session": session, "workspace": WS, "space": space, "tool": tool, "args": args })
        }
    }
}

fn ops() -> Vec<Value> {
    let me = Who::Personal(U1, None);
    let editor = Who::Space(U2, "editor");
    let viewer = Who::Space(U3, "viewer");
    let guest = Who::Space(U4, "guest");
    let list = |args: Value| op(me, S1, "list_mail", args);
    vec![
        op(me, S1, "list_mail_accounts", json!({})),
        op(
            Who::Personal(U1, Some(W1)),
            S1,
            "list_mail_accounts",
            json!({}),
        ),
        // A personal turn naming the space's workspace sees no space row.
        op(
            Who::Personal(U1, Some(WS)),
            S1,
            "list_mail_accounts",
            json!({}),
        ),
        op(editor, S3, "list_mail_accounts", json!({})),
        op(guest, "", "list_mail_accounts", json!({})),
        list(json!({})),
        list(json!({ "status": "all", "limit": 4 })),
        list(json!({ "status": "all" })),
        list(json!({ "query": "a_c" })),
        list(json!({ "query": "50%" })),
        list(json!({ "query": " ALICE " })),
        list(json!({ "query": "percent" })),
        list(json!({ "unread": true })),
        list(json!({ "account_id": acc(3) })),
        list(json!({ "account_id": acc(5) })),
        list(json!({ "account_id": acc(2), "status": "all" })),
        list(json!({ "account_id": "nope" })),
        list(json!({ "status": "draft" })),
        op(viewer, S2, "list_mail", json!({ "status": "all" })),
        op(guest, "", "list_mail", json!({ "status": "all" })),
        op(me, S1, "read_mail", json!({ "id": msg(1) })),
        op(me, S1, "read_mail", json!({ "id": msg(3) })),
        op(me, S1, "read_mail", json!({ "id": msg(4) })),
        op(me, S1, "read_mail", json!({ "id": msg(10) })),
        op(me, S1, "read_mail", json!({ "id": "nope" })),
        op(viewer, S2, "read_mail", json!({ "id": msg(4) })),
        op(guest, "", "read_mail", json!({ "id": msg(4) })),
        op(
            me,
            S1,
            "save_mail_draft",
            json!({ "reply_to": msg(1), "reply_all": true, "body": "Thanks!\n\n" }),
        ),
        op(
            me,
            S1,
            "save_mail_draft",
            json!({ "account_id": acc(1), "to": "Jane Doe <jane@y.de>, a@b.de", "subject": "Hi  ", "body": "x  y\n z" }),
        ),
        op(
            me,
            S1,
            "save_mail_draft",
            json!({ "account_id": acc(6), "to": "z@y.de", "body": "" }),
        ),
        op(
            me,
            S1,
            "save_mail_draft",
            json!({ "account_id": acc(3), "to": "a@b.de", "body": "x" }),
        ),
        op(
            me,
            S1,
            "save_mail_draft",
            json!({ "account_id": acc(4), "to": "a@b.de", "body": "x" }),
        ),
        op(
            viewer,
            S2,
            "save_mail_draft",
            json!({ "account_id": acc(4), "to": "a@b.de", "body": "x" }),
        ),
        op(
            editor,
            S3,
            "save_mail_draft",
            json!({ "account_id": acc(4), "to": "c@d.de", "body": "space" }),
        ),
        op(
            editor,
            S3,
            "save_mail_draft",
            json!({ "reply_to": msg(4), "body": "re" }),
        ),
        op(
            guest,
            "",
            "save_mail_draft",
            json!({ "account_id": acc(4), "to": "a@b.de", "body": "x" }),
        ),
        op(me, S1, "send_mail_draft", json!({ "id": msg(5) })),
        op(me, S1, "send_mail_draft", json!({ "id": msg(5) })),
        op(me, S1, "send_mail_draft", json!({ "id": msg(7) })),
        op(me, S1, "send_mail_draft", json!({ "id": msg(8) })),
        op(me, S1, "send_mail_draft", json!({ "id": msg(3) })),
        op(me, S1, "send_mail_draft", json!({ "id": msg(6) })),
        op(viewer, S2, "send_mail_draft", json!({ "id": msg(6) })),
        op(editor, S3, "send_mail_draft", json!({ "id": msg(6) })),
        op(guest, "", "send_mail_draft", json!({ "id": msg(11) })),
        op(me, S1, "list_mail", json!({ "status": "sent" })),
    ]
}

// ── The fake mail servers ──────────────────────────────────────────

struct Fake {
    child: Child,
    smtp: u16,
    imap: u16,
    log: PathBuf,
}

impl Fake {
    fn start(d: &Path, side: &str) -> Self {
        let mut cmd = Command::new("python3");
        cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-mail.py"));
        Self::launch(cmd, d, side, 200)
    }

    /// Runs `cmd <port-file> <log>` and waits `tries` × 25 ms for the ports.
    /// The guard owns the child from spawn on, so a startup timeout or a
    /// panic while waiting still kills and reaps it.
    fn launch(mut cmd: Command, d: &Path, side: &str, tries: u32) -> Self {
        let port_file = d.join(format!("{side}-ports"));
        let log = d.join(format!("{side}-mail.jsonl"));
        let child = cmd
            .arg(&port_file)
            .arg(&log)
            .spawn()
            .expect("python3 is required for the fake mail servers");
        let mut fake = Self {
            child,
            smtp: 0,
            imap: 0,
            log,
        };
        for _ in 0..tries {
            // A half-written file does not parse yet: poll again.
            if let Ok(ports) = std::fs::read_to_string(&port_file)
                && let Some((s, i)) = ports.split_once(' ')
                && let (Ok(s), Ok(i)) = (s.trim().parse(), i.trim().parse())
            {
                (fake.smtp, fake.imap) = (s, i);
                return fake;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("fake mail servers did not start");
    }

    /// What the servers received, sorted: Sent copies arrive after the answers.
    fn received(&self) -> Vec<Value> {
        let mut lines: Vec<String> = std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        lines.sort();
        lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ── Running both sides ─────────────────────────────────────────────

fn node(url: &str, d: &Path, ops: &[Value]) -> Vec<Value> {
    let repo = common::node_reference();
    let (ops_file, out_file) = (d.join("node-ops.json"), d.join("node-out.json"));
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let out = Command::new(repo.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/mail-db.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&repo)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", d.join("home"))
        .env("TMPDIR", "/tmp")
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", d.join("ws"))
        .env("DATABASE_URL", url)
        .env("STORAGE_MODE", "external")
        .env("MAIL_OPS", &ops_file)
        .env("MAIL_OUT", &out_file)
        .env("MAIL_CHANNEL", acc(5))
        .env("MASTER_KEY", MASTER_KEY)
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
        "mail db peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(&std::fs::read_to_string(out_file).unwrap()).unwrap()
}

/// `vault.getSystemSecret(name)` for the test: decrypt the active system
/// row (octipus-api's read adds the access count and audit).
fn secret(db: PgPool) -> octipus_tools::mail::pg::SystemSecret {
    let keys = Arc::new(VaultKeys::new(MASTER_KEY).unwrap());
    Box::new(move |name| {
        let (db, keys) = (db.clone(), Arc::clone(&keys));
        Box::pin(async move {
            let row: Option<(String, String, String, i32)> = sqlx::query_as(
                "SELECT encrypted_value, encryption_iv, encryption_auth_tag, key_version FROM vault
                 WHERE user_id = 'system' AND scope = 'system' AND is_active AND name = $1 LIMIT 1",
            )
            .bind(name)
            .fetch_optional(&db)
            .await
            .unwrap();
            let (encrypted_value, encryption_iv, encryption_auth_tag, key_version) = row?;
            let ct = VaultCiphertext {
                encrypted_value,
                encryption_iv,
                encryption_auth_tag,
                key_version,
            };
            Some(keys.decrypt_row(system_row(), &ct).unwrap().plaintext)
        })
    })
}

fn context(op: &Value) -> ToolContext {
    let space = op.get("space").map(|s| SpaceRun {
        workspace_id: s["workspaceId"].as_str().unwrap().into(),
        ..SpaceRun::default()
    });
    ToolContext {
        agent_id: "agent-1".into(),
        user_id: op["user"].as_str().unwrap().into(),
        session_id: op["session"].as_str().unwrap().into(),
        workspace_id: op["workspace"].as_str().map(str::to_owned),
        role: "general".into(),
        in_space: space.is_some(),
        space,
        ..ToolContext::default()
    }
}

async fn rust(db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let levels = Arc::new(SessionLevels::new(db.clone(), true));
    let host = PgMail::new(
        db.clone(),
        Arc::clone(&levels),
        secret(db.clone()),
        Box::new(|| Some(format!(" {} ", acc(5)))),
    );
    let group: Arc<dyn ToolGroup> = Arc::new(Mail::new(host));
    let mut answers = Vec::new();
    for op in ops {
        let ctx = context(op);
        let (g, tool, args) = (
            Arc::clone(&group),
            op["tool"].as_str().unwrap().to_owned(),
            op["args"].as_object().cloned().unwrap(),
        );
        let action = group
            .handlers()
            .iter()
            .find(|h| h.name == tool)
            .unwrap()
            .permission_action;
        let answer = tokio::task::spawn_blocking(move || call(g.as_ref(), &tool, &args, &ctx))
            .await
            .unwrap();
        let mut a = Map::new();
        a.insert("action".into(), action.into());
        match answer {
            Ok(r) => a.insert("result".into(), r),
            Err(ToolError::NotExecuted(m)) => a.insert("notExecuted".into(), m.into()),
            Err(ToolError::Failed(m)) => a.insert("error".into(), m.into()),
        };
        answers.push(Value::Object(a));
    }
    // The Sent copies go out after the answers, as in Node.
    tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
    levels.settle().await;
    normalized(answers)
}

fn normalized(answers: Vec<Value>) -> Vec<Value> {
    match octipus_models::js::normalize(Value::Array(answers)) {
        Value::Array(a) => a,
        other => panic!("{other}"),
    }
}

/// Answers, rows, levels and receipts, with new ids numbered by insertion
/// and fresh times and Message-ID uuids masked.
async fn snapshot(db: &PgPool, answers: Vec<Value>, received: Vec<Value>) -> Value {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT to_jsonb(m)::text FROM mail_messages m ORDER BY created_at, id")
            .fetch_all(db)
            .await
            .unwrap();
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT id::text || ' ' || coalesce(protection_level::text, '-') FROM sessions ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let mut renames = Vec::new();
    let mut n = 0;
    let rows: Vec<Value> = rows
        .iter()
        .map(|text| {
            let row: Value = serde_json::from_str(text).unwrap();
            if !row["id"].as_str().unwrap().starts_with("b0000000") {
                n += 1;
                renames.push((row["id"].as_str().unwrap().to_owned(), format!("<new {n}>")));
            }
            row
        })
        .collect();
    let mut text =
        json!({ "answers": answers, "messages": rows, "sessions": sessions, "received": received })
            .to_string();
    for (from, to) in renames {
        text = text.replace(&from, &to);
    }
    let fresh =
        regex::Regex::new(r"20(2[1-9]|[3-9]\d)-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|\+00:00)")
            .unwrap();
    let text = fresh.replace_all(&text, "<now>");
    let mid = regex::Regex::new(r"<[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}@")
        .unwrap();
    serde_json::from_str(&mid.replace_all(&text, "<uuid@")).unwrap()
}

/// One seeded database per side, copied from the migrated one.
async fn database(url: &str, admin: &PgPool, name: &str, fake: &Fake) -> (String, PgPool) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE {name} TEMPLATE octipus"
    )))
    .execute(admin)
    .await
    .unwrap();
    let url = url.replace("/octipus", &format!("/{name}"));
    let db = PgPool::connect(&url).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed(fake.smtp, fake.imap)))
        .execute(&db)
        .await
        .unwrap();
    seal_passwords(&db).await;
    (url, db)
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/mail-db.json (record with RECORD_MAIL_DB_FIXTURE=1)"),
    )
    .unwrap()
}

async fn rust_side(url: &str, admin: &PgPool, d: &Path, ops: &[Value]) -> Value {
    let fake = Fake::start(d, "rust");
    let (_, db) = database(url, admin, "rust_side", &fake).await;
    let answers = rust(&db, ops).await;
    let received = fake.received();
    drop(fake);
    snapshot(&db, answers, received).await
}

/// Facts the result must show, whatever both sides agree on.
fn assert_semantics(doc: &Value) {
    let a = &doc["answers"];
    let text = a.to_string();
    // No answer reached another user's or the channel's mailbox.
    assert!(!text.contains("Not yours"), "{text}");
    assert!(!text.contains("Channel talk"), "{text}");
    let subjects = |i: usize| -> Vec<String> {
        a[i]["result"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["subject"].as_str().unwrap().to_owned())
            .collect()
    };
    // `a_c` and `50%` are matched literally.
    assert_eq!(subjects(8), ["a_c second"]);
    assert_eq!(subjects(9), ["Quarterly 50% report"]);
    // The guest reaches nothing; the viewer reads but cannot write.
    assert_eq!(a[4]["result"]["accounts"], json!([]));
    assert_eq!(subjects(19), Vec::<String>::new());
    assert_eq!(a[25]["result"]["subject"], "Space hello");
    for i in [32, 42] {
        assert_eq!(
            a[i]["error"],
            "Your role (viewer) cannot write in this space"
        );
    }
    // M5 and M7 (its stored `"name": null` kept) went out personally; the
    // space draft M6 went out too but is not in a personal list.
    assert_eq!(subjects(ops().len() - 1).len(), 2);
    assert_eq!(a[43]["result"]["sent"], true);
    assert!(a[45].to_string().contains(r#""name":null"#), "{}", a[45]);
    assert_eq!(
        doc["sessions"],
        json!([format!("{S1} 4"), format!("{S2} 4"), format!("{S3} -")])
    );
    // Three SMTP sends and the two IMAP account's Sent copies.
    assert_eq!(doc["received"].as_array().unwrap().len(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node_rows_and_receipts() {
    let (_pg, url, pool) = common::start_pg().await;
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    let d = tempfile::tempdir().unwrap();
    let ops = ops();

    let live = common::node_reference()
        .join("node_modules/.bin/vitest")
        .exists()
        && common::node_reference()
            .join("src/tools/mail/index.ts")
            .exists();
    let want = if live {
        let fake = Fake::start(d.path(), "node");
        let (node_url, node_db) = database(&url, &admin, "node_side", &fake).await;
        let answers = node(&node_url, d.path(), &ops);
        let received = fake.received();
        drop(fake);
        let got = snapshot(&node_db, normalized(answers), received).await;
        node_db.close().await;
        if std::env::var_os("RECORD_MAIL_DB_FIXTURE").is_some() {
            let text = serde_json::to_string_pretty(&got).unwrap();
            std::fs::write(fixture(), format!("{text}\n")).unwrap();
        }
        assert_eq!(recorded(), got, "Node no longer gives the recorded answers");
        got
    } else {
        recorded()
    };

    let got = rust_side(&url, &admin, d.path(), &ops).await;
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            got["answers"][i], want["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_eq!(
        got["messages"], want["messages"],
        "the mail_messages rows differ"
    );
    assert_eq!(
        got["sessions"], want["sessions"],
        "the session levels differ"
    );
    assert_eq!(
        got["received"], want["received"],
        "the mail servers' receipts differ"
    );
    assert_semantics(&want);
    admin.close().await;
}

/// A repository failure answers a plain message (Node: Drizzle's SQL, known
/// issue #10); a space turn without membership is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_send_no_sql_and_non_members_are_refused() {
    let (_pg, url, pool) = common::start_pg().await;
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::start(d.path(), "rust");
    let (_, db) = database(&url, &admin, "rust_side", &fake).await;
    let answers = rust(
        &db,
        &[
            op(
                Who::Personal("not-a-uuid", None),
                S1,
                "list_mail_accounts",
                json!({}),
            ),
            op(
                Who::Space("99999999-9999-4999-8999-999999999999", "editor"),
                S1,
                "list_mail",
                json!({}),
            ),
        ],
    )
    .await;
    assert_eq!(answers[0]["error"], "Mail query failed.", "{answers:?}");
    assert_eq!(answers[1]["error"], "Space not found", "{answers:?}");
    drop(fake);
    db.close().await;
    admin.close().await;
}

/// A claim compares every editable field and has exactly one winner, even
/// when two senders read the same draft before either one claims it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_drafts_and_concurrent_claims_cannot_send_twice() {
    let (_pg, url, pool) = common::start_pg().await;
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::start(d.path(), "claims");
    let (_, db) = database(&url, &admin, "claims", &fake).await;
    let host = PgMail::new(
        db.clone(),
        Arc::new(SessionLevels::new(db.clone(), true)),
        secret(db.clone()),
        Box::new(|| None),
    );
    let ctx = context(&op(Who::Personal(U1, None), S1, "", json!({})));
    let id = msg(7); // Stored name:null must survive the jsonb comparison.
    let draft = host.message(&ctx, &id).await.unwrap().unwrap();
    for field in 0..7 {
        let mut stale = draft.clone();
        match field {
            0 => stale.to_addresses[0].address = "changed@example.org".into(),
            1 => stale.cc_addresses.push(draft.to_addresses[0].clone()),
            2 => stale.subject.push_str(" changed"),
            3 => stale.body_text.push_str(" changed"),
            4 => stale.body_html = Some("<p>changed</p>".into()),
            5 => stale.in_reply_to = Some("<changed@example.org>".into()),
            _ => stale.references = Some("<changed@example.org>".into()),
        }
        assert!(
            host.claim_for_send(&ctx, &id, &stale)
                .await
                .unwrap()
                .is_none(),
            "stale field {field} claimed draft"
        );
        assert_eq!(
            host.message(&ctx, &id).await.unwrap().unwrap().status,
            "draft"
        );
    }
    let outsider = context(&op(Who::Personal(U2, None), S3, "", json!({})));
    assert!(
        host.claim_for_send(&outsider, &id, &draft)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        host.claim_for_send(&ctx, "invalid", &draft)
            .await
            .unwrap()
            .is_none()
    );

    let (a, b) = tokio::join!(
        host.claim_for_send(&ctx, &id, &draft),
        host.claim_for_send(&ctx, &id, &draft)
    );
    assert_eq!(
        usize::from(a.unwrap().is_some()) + usize::from(b.unwrap().is_some()),
        1
    );
    assert_eq!(
        host.message(&ctx, &id).await.unwrap().unwrap().status,
        "sending"
    );
    host.finish_send(
        &id,
        SendOutcome::Sent {
            message_id_header: "<claim@example.org>".into(),
        },
    )
    .await
    .unwrap();
    // A delayed failure must not overwrite a completed send.
    host.finish_send(
        &id,
        SendOutcome::Failed {
            error: "late failure".into(),
        },
    )
    .await
    .unwrap();
    let sent = host.message(&ctx, &id).await.unwrap().unwrap();
    assert_eq!(sent.status, "sent");
    assert_eq!(sent.error, None);
    assert_eq!(
        sent.message_id_header.as_deref(),
        Some("<claim@example.org>")
    );
    assert!(
        host.claim_for_send(&ctx, &id, &draft)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        fake.received().is_empty(),
        "repository claims must not perform SMTP/IMAP IO"
    );
    drop(fake);
    db.close().await;
    admin.close().await;
}

/// Query boundaries exercise the repository directly so handler validation
/// cannot conceal a missing clamp or malformed-id guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_boundaries_literal_backslash_and_query_benchmark() {
    let (_pg, url, pool) = common::start_pg().await;
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::start(d.path(), "queries");
    let (_, db) = database(&url, &admin, "queries", &fake).await;
    let host = PgMail::new(
        db.clone(),
        Arc::new(SessionLevels::new(db.clone(), true)),
        secret(db.clone()),
        Box::new(|| None),
    );
    let ctx = context(&op(Who::Personal(U1, None), S1, "", json!({})));
    let filter = |limit| MailListFilter {
        limit,
        ..MailListFilter::default()
    };
    let all = host.list(&ctx, filter(200)).await.unwrap();
    assert!(all.len() > 1);
    for limit in [i64::MIN, 0, 1] {
        let rows = host.list(&ctx, filter(limit)).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, all[0].id);
    }
    assert_eq!(
        host.list(&ctx, filter(i64::MAX)).await.unwrap().len(),
        all.len()
    );
    sqlx::query(
        "INSERT INTO mail_messages (account_id, user_id, status, from_address,
             to_addresses, cc_addresses, subject, snippet, body_text, date)
         SELECT account_id, user_id, status, from_address, to_addresses,
             cc_addresses, subject, snippet, body_text, date
         FROM mail_messages CROSS JOIN generate_series(1, 210) WHERE id = $1::uuid",
    )
    .bind(msg(1))
    .execute(&db)
    .await
    .unwrap();
    for (limit, expected) in [(199, 199), (200, 200), (201, 200), (i64::MAX, 200)] {
        assert_eq!(
            host.list(&ctx, filter(limit)).await.unwrap().len(),
            expected
        );
    }
    assert!(
        host.list(
            &ctx,
            MailListFilter {
                account_id: Some("not-a-uuid".into()),
                ..filter(200)
            }
        )
        .await
        .unwrap()
        .is_empty()
    );
    sqlx::query("UPDATE mail_messages SET subject = $1 WHERE id = $2::uuid")
        .bind(r"C:\mail")
        .bind(msg(12))
        .execute(&db)
        .await
        .unwrap();
    let query = MailListFilter {
        q: Some(r"\".into()),
        ..filter(200)
    };
    let found = host.list(&ctx, query.clone()).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, msg(12));
    let start = std::time::Instant::now();
    for _ in 0..30 {
        let rows = host.list(&ctx, query.clone()).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, msg(12));
    }
    eprintln!(
        "30 isolated mail-list queries: {:?} (observational)",
        start.elapsed()
    );
    drop(fake);
    db.close().await;
    admin.close().await;
}

/// Startup that never reports ports must not leave its child running.
#[test]
fn fake_startup_timeout_kills_the_child() {
    let d = tempfile::tempdir().unwrap();
    let pid_file = d.path().join("pid");
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg("echo $$ > \"$0\"; exec sleep 300")
        .arg(&pid_file);
    let dir = d.path().to_owned();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        Fake::launch(cmd, &dir, "stall", 40)
    }));
    assert!(panicked.is_err(), "startup must time out");
    let pid = std::fs::read_to_string(&pid_file).expect("child wrote its pid");
    let proc_dir = PathBuf::from(format!("/proc/{}", pid.trim()));
    assert!(
        !proc_dir.exists(),
        "stalled child {} still alive",
        pid.trim()
    );
}
