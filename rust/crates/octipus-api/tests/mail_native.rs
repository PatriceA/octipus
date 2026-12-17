//! `/api/mail/*` (tag `mail`, 17 operations) with the Node reference
//! unreachable (`127.0.0.1:1`): answered natively (67921d0e wave 2, D14).
//! Accounts and their vault passwords, an IMAP and a POP3 sync against
//! scripted local servers, MIME parsing for the message view and the
//! attachment download, read marks, drafts, the client shapes and the
//! space scope.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, StatusCode};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tower::ServiceExt;

const ADMIN: &str = "51515151-5151-4515-8515-515151515151";
const USER: &str = "52525252-5252-4525-8525-525252525252";
const VIEWER: &str = "53535353-5353-4535-8535-535353535353";
const SPACE: &str = "54545454-5454-4545-8545-545454545454";

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ADMIN}', 'mail-admin', true),
           ('{USER}', 'mail-user', false), ('{VIEWER}', 'mail-viewer', false);
         INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{ADMIN}', 'default', 'Default', 'default', true, 'personal'),
           ('{USER}', 'default', 'Default', 'default', true, 'personal'),
           ('{VIEWER}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
           ('{SPACE}', '{ADMIN}', 'owner'), ('{SPACE}', '{VIEWER}', 'viewer');
         INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"mail\"]', 'json', 'modules');"
    )))
    .execute(pool)
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (id, name, admin) in [
        (ADMIN, "mail-admin", true),
        (USER, "mail-user", false),
        (VIEWER, "mail-viewer", false),
    ] {
        let session = json!({
            "userId": id, "username": name, "isAdmin": admin,
            "createdAt": iso(now), "lastActivityAt": iso(now),
            "expiresAt": iso(now + chrono::Duration::hours(1))
        });
        sqlx::query(
            "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
        )
        .bind(session_cache_key(name))
        .bind(session.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
}

struct Res {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Res {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
}

async fn send(
    app: &Router,
    token: Option<&str>,
    space: bool,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Res {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    if space {
        req = req.header("x-octipus-workspace", SPACE);
    }
    let mut req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    Res {
        status: parts.status,
        headers: parts.headers,
        bytes: to_bytes(body, usize::MAX).await.unwrap().to_vec(),
    }
}

async fn call(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let r = send(app, Some("mail-admin"), false, method, path, body).await;
    (r.status, r.json())
}

type Script = Arc<dyn Fn(&str) -> Vec<u8> + Send + Sync>;

/// A line-driven server on 127.0.0.1: `greeting`, then `script(line)` per line.
async fn server(greeting: &'static str, script: Script) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = l.accept().await {
            let script = script.clone();
            tokio::spawn(async move {
                let mut s = BufReader::new(stream);
                let _ = s.get_mut().write_all(greeting.as_bytes()).await;
                loop {
                    let mut line = String::new();
                    if s.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let answer = script(line.trim_end());
                    let _ = s.get_mut().write_all(&answer).await;
                }
            });
        }
    });
    port
}

fn rfc2822(ago_hours: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::hours(ago_hours)).to_rfc2822()
}

fn internal(ago_hours: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::hours(ago_hours))
        .format("%d-%b-%Y %H:%M:%S +0000")
        .to_string()
}

fn messages() -> (String, String) {
    let m1 = format!(
        "Message-ID: <m1@x.org>\r\nFrom: Bob <bob@x.org>\r\nTo: ann@x.org\r\nSubject: First\r\nDate: {}\r\n\r\nHello Ann\r\n",
        rfc2822(2)
    );
    let m2 = format!(
        "Message-ID: <m2@x.org>\r\nFrom: Carol <carol@x.org>\r\nTo: ann@x.org\r\nSubject: Report\r\nDate: {}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p onclick=\"x()\">The <b>report</b><script>bad()</script></p>\r\n--b\r\nContent-Type: application/pdf; name=\"r 1.pdf\"\r\nContent-Disposition: attachment; filename=\"r 1.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nUERGIQ==\r\n--b\r\nContent-Type: text/html; name=\"x.html\"\r\nContent-Disposition: attachment; filename=\"x.html\"\r\n\r\n<script>alert(1)</script>\r\n--b--\r\n",
        rfc2822(1)
    );
    (m1, m2)
}

fn imap_script(m1: String, m2: String) -> Script {
    Arc::new(move |line: &str| {
        let (tag, cmd) = line.split_once(' ').unwrap_or((line, ""));
        let ok = format!("{tag} OK done\r\n");
        let body = match cmd {
            c if c.starts_with("LOGIN \"ann@x.org\" \"pw\"") => String::new(),
            c if c.starts_with("LOGIN") => {
                return format!("{tag} NO [AUTHENTICATIONFAILED] nope\r\n").into_bytes();
            }
            "EXAMINE \"INBOX\"" => {
                "* 2 EXISTS\r\n* OK [UIDVALIDITY 7] v\r\n* OK [UIDNEXT 3] n\r\n".into()
            }
            c if c.starts_with("UID SEARCH SINCE") || c == "UID SEARCH UID 1:*" => {
                "* SEARCH 1 2\r\n".into()
            }
            // RFC 3501: `n:*` past the last UID still answers the last one.
            "UID SEARCH UID 3:*" => "* SEARCH 2\r\n".into(),
            "UID FETCH 1,2 (UID FLAGS RFC822.SIZE INTERNALDATE)" => format!(
                "* 1 FETCH (UID 1 FLAGS (\\Seen) RFC822.SIZE {} INTERNALDATE \"{}\")\r\n* 2 FETCH (UID 2 FLAGS () RFC822.SIZE {} INTERNALDATE \"{}\")\r\n",
                m1.len(),
                internal(2),
                m2.len(),
                internal(1)
            ),
            c if c.starts_with("UID FETCH 1 ") || c.starts_with("UID FETCH 2 ") => {
                let (uid, m) = if c.starts_with("UID FETCH 1 ") {
                    (1, &m1)
                } else {
                    (2, &m2)
                };
                let mut out =
                    format!("* {uid} FETCH (UID {uid} BODY[] {{{}}}\r\n", m.len()).into_bytes();
                out.extend_from_slice(m.as_bytes());
                out.extend_from_slice(format!(")\r\n{ok}").as_bytes());
                return out;
            }
            "LOGOUT" => "* BYE\r\n".into(),
            _ => return format!("{tag} BAD unknown\r\n").into_bytes(),
        };
        format!("{body}{ok}").into_bytes()
    })
}

fn pop3_script(m: String) -> Script {
    Arc::new(move |line: &str| {
        let head = &m[..m.find("\r\n\r\n").unwrap() + 2];
        match line {
            "USER ann" | "QUIT" => "+OK\r\n".into(),
            "PASS secret" => "+OK in\r\n".into(),
            "UIDL" => "+OK\r\n1 pop-1\r\n.\r\n".into(),
            "LIST" => format!("+OK\r\n1 {}\r\n.\r\n", m.len()),
            "TOP 1 0" => format!("+OK\r\n{head}\r\n.\r\n"),
            "RETR 1" => format!("+OK\r\n{m}.\r\n"),
            _ => "-ERR unknown\r\n".into(),
        }
        .into_bytes()
    })
}

#[tokio::test]
async fn mail_group_answers_without_node() {
    let (_pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let env: Env = [("MASTER_KEY".into(), uuid::Uuid::new_v4().to_string())]
        .into_iter()
        .collect();
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));
    let (m1, m2) = messages();
    let imap = server("* OK IMAP ready\r\n", imap_script(m1, m2)).await;

    // ── auth and input ──
    let r = send(&app, None, false, "GET", "/api/mail/accounts", None).await;
    assert_eq!(
        (r.status, r.json()),
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" })
        )
    );
    let account = json!({
        "address": "ann@x.org", "label": " Ann ",
        "incoming": { "host": "127.0.0.1", "port": imap, "security": "none" },
        "passwords": { "incoming": "pw", "outgoing": "" },
    });
    let r = send(
        &app,
        Some("mail-user"),
        false,
        "POST",
        "/api/mail/accounts",
        Some(account.clone()),
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "127.0.0.1 is on the local network; only an admin can set up a mailbox there" })
        )
    );
    let mut bad = account.clone();
    bad["incoming"]["port"] = json!(0);
    assert_eq!(
        call(&app, "POST", "/api/mail/accounts", Some(bad)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut bad = account.clone();
    bad["address"] = json!("not mail");
    assert_eq!(
        call(&app, "POST", "/api/mail/accounts", Some(bad)).await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "The address is not an email address" })
        )
    );

    // ── create, list ──
    let (s, a) = call(&app, "POST", "/api/mail/accounts", Some(account)).await;
    assert_eq!(s, StatusCode::CREATED, "{a}");
    let id = a["id"].as_str().unwrap().to_owned();
    assert_eq!(a["label"], "Ann");
    assert_eq!(
        a["incoming"],
        json!({ "host": "127.0.0.1", "port": imap, "security": "none", "username": "ann@x.org" })
    );
    assert_eq!(a["folder"], "INBOX");
    assert_eq!(
        a["passwordSet"],
        json!({ "incoming": true, "outgoing": false })
    );
    assert_eq!(a["lastSyncAt"], Value::Null);
    let (s, list) = call(&app, "GET", "/api/mail/accounts", None).await;
    assert_eq!((s, list.as_array().unwrap().len()), (StatusCode::OK, 1));
    assert_eq!(list[0], a);

    // ── IMAP sync, then the second sync finds nothing new ──
    let (s, synced) = call(&app, "POST", &format!("/api/mail/accounts/{id}/sync"), None).await;
    assert_eq!(
        (s, synced),
        (StatusCode::OK, json!({ "stored": 2, "more": false }))
    );
    let state: String = sqlx::query_scalar("SELECT sync_state::text FROM mail_accounts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&state).unwrap(),
        json!({ "lastUid": 2, "uidValidity": "7" })
    );
    let (_, synced) = call(&app, "POST", &format!("/api/mail/accounts/{id}/sync"), None).await;
    assert_eq!(synced, json!({ "stored": 0, "more": false }));

    // ── messages ──
    let (s, rows) = call(&app, "GET", "/api/mail/messages?limit=10", None).await;
    assert_eq!(s, StatusCode::OK);
    let rows = rows.as_array().unwrap().clone();
    assert_eq!(
        rows.iter()
            .map(|r| r["subject"].clone())
            .collect::<Vec<_>>(),
        [json!("Report"), json!("First")]
    );
    assert_eq!(rows[0]["unread"], true);
    assert_eq!(rows[1]["unread"], false);
    assert_eq!(rows[0]["hasAttachments"], true);
    assert_eq!(
        rows[0]["from"],
        json!({ "name": "Carol", "address": "carol@x.org" })
    );
    let report = rows[0]["id"].as_str().unwrap().to_owned();
    let first = rows[1]["id"].as_str().unwrap().to_owned();
    let (_, q) = call(&app, "GET", "/api/mail/messages?q=carol", None).await;
    assert_eq!(q.as_array().unwrap().len(), 1);
    let before = format!(
        "/api/mail/messages?before={}&beforeId={report}",
        rows[0]["date"].as_str().unwrap()
    );
    let (_, older) = call(&app, "GET", &before, None).await;
    assert_eq!(older[0]["id"], json!(first));
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("/api/mail/messages?before=nope&beforeId={report}"),
            None
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "before is not a date" })
        )
    );
    assert_eq!(
        call(&app, "GET", "/api/mail/messages?status=lost", None)
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let (s, v) = call(&app, "GET", &format!("/api/mail/messages/{report}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["html"], "<p>The <b>report</b></p>");
    assert_eq!(v["text"], "The report");
    assert_eq!(v["rawKept"], true);
    assert_eq!(v["messageIdHeader"], "<m2@x.org>");
    assert_eq!(v["revision"].as_str().unwrap().len(), 64);
    assert_eq!(
        v["attachments"],
        json!([
            { "index": 0, "filename": "r 1.pdf", "contentType": "application/pdf", "size": 4 },
            { "index": 1, "filename": "x.html", "contentType": "text/html", "size": 25 }
        ])
    );
    let r = send(
        &app,
        Some("mail-admin"),
        false,
        "GET",
        &format!("/api/mail/messages/{report}/attachments/0"),
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.bytes.as_slice()),
        (StatusCode::OK, b"PDF!".as_slice())
    );
    assert_eq!(r.headers["content-type"], "application/pdf");
    assert_eq!(
        r.headers["content-disposition"],
        "attachment; filename=\"r%201.pdf\"; filename*=UTF-8''r%201.pdf"
    );
    assert_eq!(r.headers["x-content-type-options"], "nosniff");
    let r = send(
        &app,
        Some("mail-admin"),
        false,
        "GET",
        &format!("/api/mail/messages/{report}/attachments/1"),
        None,
    )
    .await;
    assert_eq!(r.headers["content-type"], "application/octet-stream");
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("/api/mail/messages/{report}/attachments/7"),
            None
        )
        .await,
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Attachment not found" })
        )
    );
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("/api/mail/messages/{report}/attachments/x"),
            None
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Another user's scope reaches none of it.
    let r = send(
        &app,
        Some("mail-user"),
        false,
        "GET",
        &format!("/api/mail/messages/{report}"),
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Message not found" })
        )
    );
    let r = send(
        &app,
        Some("mail-user"),
        false,
        "GET",
        "/api/mail/accounts",
        None,
    )
    .await;
    assert_eq!(r.json(), json!([]));

    // ── read marks ──
    let (s, m) = call(
        &app,
        "PATCH",
        &format!("/api/mail/messages/{report}"),
        Some(json!({ "unread": false })),
    )
    .await;
    assert_eq!(
        (s, m["unread"].clone(), m.get("text")),
        (StatusCode::OK, json!(false), None)
    );
    assert_eq!(
        call(
            &app,
            "PATCH",
            &format!("/api/mail/messages/{report}"),
            Some(json!({}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (_, b) = call(
        &app,
        "POST",
        "/api/mail/client/messages/batch",
        Some(json!({ "ids": [report, "nope"], "action": "unread" })),
    )
    .await;
    assert_eq!(b, json!({ "done": [report], "failed": ["nope"] }));

    // ── client shapes ──
    sqlx::query("INSERT INTO email_triage_labels (user_id, provider, message_id, from_email, subject, snippet, label_source, label_priority, label_category) VALUES ($1::uuid, $2, $3, 'c', 's', 'n', 'user', 'high', 'work')")
        .bind(ADMIN)
        .bind(format!("imap:{id}"))
        .bind(&report)
        .execute(&pool)
        .await
        .unwrap();
    let (s, page) = call(
        &app,
        "GET",
        &format!("/api/mail/client/messages?account={id}&limit=1"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(page["provider"], Value::Null);
    assert_eq!(page["mailbox"], json!(format!("imap:{id}")));
    assert_eq!(page["unreadCount"], 1);
    assert_eq!(
        page["items"][0]["from"],
        json!({ "name": "Carol", "email": "carol@x.org" })
    );
    assert_eq!(
        page["items"][0]["triage"],
        json!({ "priority": "high", "category": "work", "source": "owner" })
    );
    let token = page["nextPageToken"].as_str().unwrap();
    let (_, next) = call(
        &app,
        "GET",
        &format!("/api/mail/client/messages?account={id}&pageToken={token}"),
        None,
    )
    .await;
    assert_eq!(next["items"][0]["id"], json!(first));
    assert_eq!(next.get("unreadCount"), None);
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("/api/mail/client/messages?account={id}&pageToken=x"),
            None
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid page token" })
        )
    );
    assert_eq!(
        call(&app, "GET", "/api/mail/client/messages?account=nope", None).await,
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Mail account not found" })
        )
    );
    assert_eq!(
        call(&app, "GET", "/api/mail/client/messages", None).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (_, read) = call(
        &app,
        "GET",
        &format!("/api/mail/client/messages/{report}"),
        None,
    )
    .await;
    assert_eq!(read["body"], "The report");
    assert_eq!(
        read["attachments"][0],
        json!({ "id": "0", "name": "r 1.pdf", "size": 4, "contentType": "application/pdf" })
    );
    assert_eq!(read["sendError"], Value::Null);

    // ── drafts ──
    let (s, d) = call(
        &app,
        "POST",
        "/api/mail/drafts",
        Some(json!({ "accountId": id, "to": "Dan <dan@x.org>, eve@x.org", "subject": "Hi", "body": "Hello" })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    assert_eq!(d["status"], "draft");
    assert_eq!(
        d["to"],
        json!([{ "name": "Dan", "address": "dan@x.org" }, { "address": "eve@x.org" }])
    );
    let draft = d["id"].as_str().unwrap().to_owned();
    let (s, d2) = call(
        &app,
        "PATCH",
        &format!("/api/mail/drafts/{draft}"),
        Some(json!({ "subject": "Hi again" })),
    )
    .await;
    assert_eq!(
        (s, d2["subject"].clone()),
        (StatusCode::OK, json!("Hi again"))
    );
    assert_ne!(d2["revision"], d["revision"]);
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/mail/drafts/{draft}/send"),
            Some(json!({ "confirm": false }))
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Sending needs confirm: true" })
        )
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/mail/drafts/{draft}/send"),
            Some(json!({ "confirm": true, "expectedRevision": d["revision"] }))
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "The draft changed after review. Reload it and review the new content before sending." })
        )
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/mail/drafts/{draft}/send"),
            Some(json!({ "confirm": true, "expectedRevision": d2["revision"] }))
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "This mail account has no outgoing server" })
        )
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/mail/drafts/{report}/send"),
            Some(json!({ "confirm": true }))
        )
        .await,
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "This message is not a draft" })
        )
    );
    let (s, reply) = call(
        &app,
        "POST",
        "/api/mail/drafts",
        Some(json!({ "replyTo": first, "body": "Thanks" })),
    )
    .await;
    assert_eq!(
        (s, reply["subject"].clone()),
        (StatusCode::CREATED, json!("Re: First"))
    );
    assert_eq!(
        reply["to"],
        json!([{ "name": "Bob", "address": "bob@x.org" }])
    );
    assert_eq!(reply["inReplyTo"], "<m1@x.org>");
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/mail/drafts",
            Some(json!({ "to": "a@x.org" }))
        )
        .await,
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Mail account not found" })
        )
    );
    assert_eq!(
        call(&app, "DELETE", &format!("/api/mail/drafts/{draft}"), None).await,
        (StatusCode::OK, json!({ "deleted": true }))
    );
    assert_eq!(
        call(&app, "DELETE", &format!("/api/mail/drafts/{draft}"), None).await,
        (StatusCode::NOT_FOUND, json!({ "error": "Draft not found" }))
    );

    // ── space scope: a viewer reads the space's (none), sets nothing up ──
    let r = send(
        &app,
        Some("mail-viewer"),
        true,
        "GET",
        "/api/mail/accounts",
        None,
    )
    .await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, json!([])));
    let r = send(
        &app,
        Some("mail-viewer"),
        true,
        "POST",
        "/api/mail/accounts",
        Some(json!({ "address": "team@x.org", "incoming": { "host": "127.0.0.1", "port": 1, "security": "none" } })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json());
    assert_eq!(r.json()["code"], "forbidden_role");
    let r = send(
        &app,
        Some("mail-viewer"),
        true,
        "PATCH",
        &format!("/api/mail/messages/{report}"),
        Some(json!({ "unread": true })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &app,
        Some("mail-admin"),
        true,
        "GET",
        &format!("/api/mail/messages/{report}"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // ── update: a moved server forgets its password; the test says so ──
    let (s, u) = call(
        &app,
        "PATCH",
        &format!("/api/mail/accounts/{id}"),
        Some(json!({ "label": "Inbox" })),
    )
    .await;
    assert_eq!(
        (s, u["label"].clone(), u["passwordSet"]["incoming"].clone()),
        (StatusCode::OK, json!("Inbox"), json!(true))
    );
    let (s, u) = call(
        &app,
        "PATCH",
        &format!("/api/mail/accounts/{id}"),
        Some(json!({ "incoming": { "host": "127.0.0.1", "port": imap, "security": "none", "username": "other" } })),
    )
    .await;
    assert_eq!(
        (s, u["passwordSet"]["incoming"].clone()),
        (StatusCode::OK, json!(false))
    );
    let state: String = sqlx::query_scalar("SELECT sync_state::text FROM mail_accounts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "{}");
    assert_eq!(
        call(&app, "POST", &format!("/api/mail/accounts/{id}/test"), None).await,
        (
            StatusCode::OK,
            json!({ "incoming": "No password is stored", "outgoing": null })
        )
    );
    let (_, synced) = call(&app, "POST", &format!("/api/mail/accounts/{id}/sync"), None).await;
    assert_eq!(
        synced,
        json!({ "stored": 0, "more": false, "error": "No password is stored for this mailbox" })
    );
    let (_, list) = call(&app, "GET", "/api/mail/accounts", None).await;
    assert_eq!(
        list[0]["lastError"],
        "No password is stored for this mailbox"
    );
    assert_eq!(
        call(
            &app,
            "PATCH",
            "/api/mail/accounts/aaaaaaaa-0000-4000-8000-000000000009",
            Some(json!({ "label": "x" }))
        )
        .await,
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Mail account not found" })
        )
    );

    // ── POP3 ──
    let m3 = format!(
        "Message-ID: <m3@x.org>\r\nFrom: pop@x.org\r\nTo: ann@x.org\r\nSubject: Over POP3\r\nDate: {}\r\n\r\nvia pop\r\n",
        rfc2822(0)
    );
    let pop = server("+OK POP3 ready\r\n", pop3_script(m3)).await;
    let (s, p) = call(
        &app,
        "POST",
        "/api/mail/accounts",
        Some(json!({
            "address": "ann@x.org", "protocol": "pop3",
            "incoming": { "host": "127.0.0.1", "port": pop, "security": "none", "username": "ann" },
            "passwords": { "incoming": "secret" },
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{p}");
    let pid = p["id"].as_str().unwrap().to_owned();
    let (_, synced) = call(
        &app,
        "POST",
        &format!("/api/mail/accounts/{pid}/sync"),
        None,
    )
    .await;
    assert_eq!(synced, json!({ "stored": 1, "more": false }));
    let (_, synced) = call(
        &app,
        "POST",
        &format!("/api/mail/accounts/{pid}/sync"),
        None,
    )
    .await;
    assert_eq!(synced, json!({ "stored": 0, "more": false }));
    let (_, pops) = call(
        &app,
        "GET",
        &format!("/api/mail/messages?account={pid}"),
        None,
    )
    .await;
    assert_eq!(
        (pops[0]["subject"].clone(), pops[0]["unread"].clone()),
        (json!("Over POP3"), json!(true))
    );

    // ── delete: messages and passwords go with the account ──
    assert_eq!(
        call(&app, "DELETE", &format!("/api/mail/accounts/{pid}"), None).await,
        (StatusCode::OK, json!({ "deleted": true }))
    );
    assert_eq!(
        call(&app, "DELETE", &format!("/api/mail/accounts/{pid}"), None).await,
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Mail account not found" })
        )
    );
    let live: i64 =
        sqlx::query_scalar("SELECT count(*) FROM vault WHERE name LIKE 'mail:%' AND is_active")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(live, 0);
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mail_messages WHERE account_id = $1::uuid")
            .bind(&pid)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}
