//! The local index of Gmail and Outlook headers (src/core/email/mail-index.ts,
//! docs/MAIL.md): lists, search and the inbox count served from
//! `email_index` when the mailbox's index is fresh, kept current by Gmail
//! history / Graph delta syncs. Never a body or an attachment.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::mailbox::{self, GMAIL_ID, ListOptions};
use super::normalize::{gmail_header, normalize_gmail, normalize_m365, parse_address_list};
use super::{MErr, Mail, Obj, cut, enc, iso, lock, now_ms, parse_ms};
use crate::AppState;

const WINDOW_DAYS: i64 = 90;
const DAY_MS: i64 = 24 * 60 * 60_000;
const GMAIL_BACKFILL_MAX: usize = 2000;
const FRESH_MS: i64 = 10 * 60_000;
const SYNC_EVERY_MS: i64 = 3 * 60_000;
#[allow(dead_code)] // the scheduler tick (sync_due_mail_indexes) is wired by the parent
const ACTIVE_FOR_MS: i64 = 14 * DAY_MS;
const SYNC_DEADLINE_MS: i64 = 2 * 60_000;
#[allow(dead_code)] // the scheduler tick (sync_due_mail_indexes) is wired by the parent
const SWEEP_MAX: i64 = 25;
#[allow(dead_code)] // the scheduler tick (sync_due_mail_indexes) is wired by the parent
const SWEEP_PARALLEL: usize = 3;
const GRAPH_PAGES_PER_RUN: usize = 40;
const GMAIL_HISTORY_PAGES: usize = 20;
const INDEX_TOKEN: &str = "i.";
const LIVE_TOKEN: &str = "l.";
const GMAIL_INDEX_METADATA: &str = "format=metadata&metadataHeaders=From&metadataHeaders=To&metadataHeaders=Cc&metadataHeaders=Subject&metadataHeaders=Date";
const GRAPH_INDEX_SELECT: &str = "id,conversationId,subject,from,toRecipients,ccRecipients,receivedDateTime,isRead,bodyPreview,hasAttachments,flag";
/// `GRAPH_INDEX_FOLDERS`: index folder → Graph well-known folder.
const GRAPH_FOLDERS: [(&str, &str); 5] = [
    ("inbox", "inbox"),
    ("sent", "sentitems"),
    ("drafts", "drafts"),
    ("archive", "archive"),
    ("trash", "deleteditems"),
];

fn error_text(e: &MErr) -> String {
    cut(e.msg(), 200).to_owned()
}

fn http_status(e: &MErr, code: u16) -> bool {
    let needle = format!("HTTP {code}");
    e.msg().match_indices(&needle).any(|(i, _)| {
        !e.msg()[i + needle.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
    })
}

// ── flags and rows ───────────────────────────────────────────────────────

#[derive(Default, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
struct Flags {
    inbox: bool,
    sent: bool,
    drafts: bool,
    archive: bool,
    trash: bool,
    starred: bool,
    unread: bool,
}

/// `gmailFlags`.
fn gmail_flags(msg: &Value) -> Flags {
    let labels: HashSet<&str> = msg
        .get("labelIds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (inbox, sent, drafts, trash) = (
        labels.contains("INBOX"),
        labels.contains("SENT"),
        labels.contains("DRAFT"),
        labels.contains("TRASH"),
    );
    Flags {
        inbox,
        sent,
        drafts,
        trash,
        archive: !inbox
            && !sent
            && !drafts
            && !trash
            && !labels.contains("SPAM")
            && !labels.contains("CHAT"),
        starred: labels.contains("STARRED"),
        unread: labels.contains("UNREAD"),
    }
}

/// `graphFlags`.
fn graph_flags(msg: &Value, folder: &str) -> Flags {
    Flags {
        inbox: folder == "inbox",
        sent: folder == "sent",
        drafts: folder == "drafts",
        archive: folder == "archive",
        trash: folder == "trash",
        starred: msg.pointer("/flag/flagStatus").and_then(Value::as_str) == Some("flagged"),
        unread: msg.get("isRead") == Some(&Value::Bool(false)),
    }
}

fn addresses(list: &[Value]) -> Value {
    Value::Array(
        list.iter()
            .filter(|a| a["email"].as_str().is_some_and(|e| !e.is_empty()))
            .take(50)
            .map(|a| {
                let mut o = Obj::new();
                if let Some(n) = a
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                {
                    o.insert("name".into(), cut(n, 200).into());
                }
                o.insert(
                    "email".into(),
                    cut(a["email"].as_str().unwrap_or_default(), 320).into(),
                );
                Value::Object(o)
            })
            .collect(),
    )
}

/// One `email_index` row, as JSON for `jsonb_to_recordset`.
fn row(user: &str, provider: &str, item: &Value, f: Flags, cc: &Value) -> Option<Value> {
    let at = parse_ms(item["receivedAt"].as_str().unwrap_or_default())?;
    let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or_default();
    Some(json!({
        "user_id": user, "provider": provider, "message_id": s("id"),
        "thread_id": item.get("threadId").filter(|t| !t.is_null()),
        "inbox": f.inbox, "sent": f.sent, "drafts": f.drafts, "archive": f.archive, "trash": f.trash,
        "starred": f.starred, "unread": f.unread,
        "from_name": item.pointer("/from/name").and_then(Value::as_str).map(|n| cut(n, 200).to_owned()),
        "from_email": cut(&item.pointer("/from/email").and_then(Value::as_str).unwrap_or_default().to_lowercase(), 320),
        "to": addresses(item.get("to").and_then(Value::as_array).map_or(&[][..], Vec::as_slice)),
        "cc": cc, "subject": cut(s("subject"), 1000), "snippet": cut(s("snippet"), 300),
        "received_at": iso(at), "has_attachments": item.get("hasAttachments").filter(|h| h.is_boolean()),
    }))
}

fn gmail_index_row(user: &str, msg: &Value) -> Option<Value> {
    let cc = parse_address_list(gmail_header(msg, "cc"));
    row(
        user,
        "google",
        &normalize_gmail(msg),
        gmail_flags(msg),
        &addresses(&cc),
    )
}

fn graph_index_row(user: &str, msg: &Value, folder: &str) -> Option<Value> {
    let cc: Vec<Value> = msg
        .get("ccRecipients")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|r| {
                    let mut o = Obj::new();
                    if let Some(n) = r.pointer("/emailAddress/name").and_then(Value::as_str) {
                        o.insert("name".into(), n.into());
                    }
                    o.insert(
                        "email".into(),
                        r.pointer("/emailAddress/address")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .into(),
                    );
                    Value::Object(o)
                })
                .collect()
        })
        .unwrap_or_default();
    row(
        user,
        "microsoft",
        &normalize_m365(msg),
        graph_flags(msg, folder),
        &addresses(&cc),
    )
}

// ── change feeds ─────────────────────────────────────────────────────────

/// `parseGmailHistory`: `(upsert, remove)` in record order.
fn parse_gmail_history(records: &[Value]) -> (Vec<String>, Vec<String>) {
    let mut upsert: Vec<String> = vec![];
    let mut remove: Vec<String> = vec![];
    let ids = |r: &Value, k: &str| -> Vec<String> {
        r.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.pointer("/message/id").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    for r in records {
        for k in ["messagesAdded", "labelsAdded", "labelsRemoved"] {
            for id in ids(r, k) {
                remove.retain(|x| *x != id);
                if !upsert.contains(&id) {
                    upsert.push(id);
                }
            }
        }
        for id in ids(r, "messagesDeleted") {
            upsert.retain(|x| *x != id);
            if !remove.contains(&id) {
                remove.push(id);
            }
        }
    }
    (upsert, remove)
}

/// `graphLinkPath`: the /v1.0-relative path of one of Graph's own mail folder links.
fn graph_link_path(link: Option<&Value>) -> Option<String> {
    let url = url::Url::parse(link?.as_str()?).ok()?;
    let path = url.path();
    if url.scheme() != "https"
        || url.host_str() != Some("graph.microsoft.com")
        || !path.starts_with("/v1.0/me/mailFolders/")
    {
        return None;
    }
    Some(format!(
        "{}{}",
        &path["/v1.0".len()..],
        url.query().map(|q| format!("?{q}")).unwrap_or_default()
    ))
}

// ── page tokens ──────────────────────────────────────────────────────────

fn b64(v: &Value) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
}

fn unb64(t: &str) -> Option<Value> {
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    serde_json::from_slice(&engine.decode(t).ok()?).ok()
}

fn index_token(at_ms: i64, id: &str) -> String {
    format!("{INDEX_TOKEN}{}", b64(&json!({ "a": iso(at_ms), "i": id })))
}

fn parse_index_token(t: &str) -> Option<(i64, String)> {
    let v = unb64(&t[INDEX_TOKEN.len()..])?;
    let id = v.get("i")?.as_str()?;
    if octipus_models::js::utf16_len(id) > 1024 {
        return None;
    }
    Some((parse_ms(v.get("a")?.as_str()?)?, id.to_owned()))
}

fn live_token(before: i64, token: Option<&str>) -> String {
    let mut o = Obj::new();
    o.insert("b".into(), iso(before).into());
    if let Some(t) = token {
        o.insert("t".into(), t.into());
    }
    format!("{LIVE_TOKEN}{}", b64(&Value::Object(o)))
}

fn parse_live_token(t: &str) -> Option<(i64, Option<String>)> {
    let v = unb64(&t[LIVE_TOKEN.len()..])?;
    let token = match v.get("t") {
        None => None,
        Some(Value::String(s)) if octipus_models::js::utf16_len(s) <= 2048 => Some(s.clone()),
        Some(_) => return None,
    };
    Some((parse_ms(v.get("b")?.as_str()?)?, token))
}

// ── state ────────────────────────────────────────────────────────────────

/// `indexEnabled`: unless the owner turned it off.
pub(crate) async fn enabled(db: &PgPool, user: &str) -> Result<bool, sqlx::Error> {
    Ok(super::preferences(db, user)
        .await?
        .and_then(|p| p.get("emailIndex").cloned())
        != Some(Value::Bool(false)))
}

/// An `email_index_state` row (the default account's).
#[derive(Clone, Debug)]
struct State {
    id: String,
    provider: String,
    history_id: Option<String>,
    folders: Obj,
    backfilled_at: Option<i64>,
    covered_from: Option<i64>,
    inbox_unread: Option<i32>,
    last_sync_at: Option<i64>,
    last_error: Option<String>,
    failures: i32,
}

const STATE_COLS: &str = "id::text, provider, history_id, folders::text,
    (extract(epoch FROM backfilled_at) * 1000)::bigint, (extract(epoch FROM covered_from) * 1000)::bigint,
    inbox_unread, (extract(epoch FROM last_sync_at) * 1000)::bigint, last_error, failures";

type StateRow = (
    String,
    String,
    Option<String>,
    String,
    Option<i64>,
    Option<i64>,
    Option<i32>,
    Option<i64>,
    Option<String>,
    i32,
);

fn state_of_row(r: StateRow) -> State {
    State {
        id: r.0,
        provider: r.1,
        history_id: r.2,
        folders: serde_json::from_str(&r.3).unwrap_or_default(),
        backfilled_at: r.4,
        covered_from: r.5,
        inbox_unread: r.6,
        last_sync_at: r.7,
        last_error: r.8,
        failures: r.9,
    }
}

async fn state_of(db: &PgPool, user: &str, provider: &str) -> Result<Option<State>, sqlx::Error> {
    let r: Option<StateRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {STATE_COLS} FROM email_index_state WHERE user_id::text = $1 AND provider = $2 AND account = '' LIMIT 1"
    )))
    .bind(user)
    .bind(provider)
    .fetch_optional(db)
    .await?;
    Ok(r.map(state_of_row))
}

fn folder_complete(s: &State, f: &str) -> bool {
    s.folders.get(f).and_then(|v| v.get("complete")) == Some(&Value::Bool(true))
}

/// `isFresh`.
fn is_fresh(s: &State, folder: &str, now: i64) -> bool {
    let (Some(_), Some(last), Some(_)) = (s.backfilled_at, s.last_sync_at, s.covered_from) else {
        return false;
    };
    if now - last > FRESH_MS {
        return false;
    }
    if s.provider != "microsoft" {
        return true;
    }
    if folder == "starred" {
        GRAPH_FOLDERS.iter().all(|(f, _)| folder_complete(s, f))
    } else {
        folder_complete(s, folder)
    }
}

static OPENED: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Mutex::default);

/// `noteOpened`: a mailbox new to the index (or idle) starts reading now.
async fn note_opened(m: &Mail, provider: &str) -> Result<(), MErr> {
    let key = format!("{}\n{provider}", m.user);
    {
        let mut opened = lock(&OPENED);
        if now_ms() - opened.get(&key).copied().unwrap_or(0) < 60_000 {
            return Ok(());
        }
        if opened.len() > 5000 {
            opened.clear();
        }
        opened.insert(key, now_ms());
    }
    let r: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "INSERT INTO email_index_state (user_id, provider, account) VALUES ($1::uuid, $2, '')
         ON CONFLICT (user_id, provider, account) DO UPDATE SET last_opened_at = now()
         RETURNING (extract(epoch FROM backfilled_at) * 1000)::bigint, (extract(epoch FROM last_sync_at) * 1000)::bigint",
    )
    .bind(&m.user)
    .bind(provider)
    .fetch_optional(&m.db)
    .await?;
    let stale = match r {
        Some((Some(_), Some(last))) => now_ms() - last > SYNC_EVERY_MS,
        _ => true,
    };
    if stale {
        let (m, p) = (m.with_sel(None), provider.to_owned());
        tokio::spawn(async move {
            let _ = sync(&m, &p).await;
        });
    }
    Ok(())
}

// ── sync ─────────────────────────────────────────────────────────────────

static RUNNING: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

/// `syncMailIndex`: the default account's index, never two at once per mailbox
/// (a second call waits for the running one).
pub(crate) async fn sync(m: &Mail, provider: &str) -> Result<(), MErr> {
    let m = m.with_sel(None);
    let key = format!("{}\n{provider}", m.user);
    let gate = Arc::clone(lock(&RUNNING).entry(key).or_default());
    let Ok(_held) = gate.try_lock() else {
        let _ = gate.lock().await;
        return Ok(());
    };
    if !enabled(&m.db, &m.user).await? {
        return Ok(());
    }
    let Some(state) = state_of(&m.db, &m.user, provider).await? else {
        return Ok(());
    };
    let deadline = now_ms() + SYNC_DEADLINE_MS;
    let result = if provider == "google" {
        sync_gmail(&m, &state, deadline).await
    } else {
        sync_graph(&m, &state, deadline).await
    };
    match result {
        Ok(update) => {
            sqlx::query(
                "UPDATE email_index_state SET history_id = COALESCE($2, history_id),
                   folders = COALESCE($3::jsonb, folders),
                   backfilled_at = COALESCE(to_timestamp($4::double precision / 1000), backfilled_at),
                   covered_from = COALESCE(to_timestamp($5::double precision / 1000), covered_from),
                   inbox_unread = CASE WHEN $6 THEN $7 ELSE inbox_unread END,
                   last_sync_at = now(), last_error = NULL, failures = 0,
                   next_sync_at = now() + make_interval(secs => $8::double precision / 1000)
                 WHERE id::text = $1",
            )
            .bind(&state.id)
            .bind(update.history_id)
            .bind(update.folders.map(|f| Value::Object(f).to_string()))
            .bind(update.backfilled_at)
            .bind(update.covered_from)
            .bind(update.inbox_unread.is_some())
            .bind(update.inbox_unread.flatten())
            .bind(SYNC_EVERY_MS)
            .execute(&m.db)
            .await?;
            Ok(())
        }
        Err(e) => {
            let failures = state.failures + 1;
            let wait =
                (SYNC_EVERY_MS * 2_i64.pow(failures.clamp(0, 20).cast_unsigned())).min(60 * 60_000);
            sqlx::query(
                "UPDATE email_index_state SET last_error = $2, failures = $3,
                   next_sync_at = now() + make_interval(secs => $4::double precision / 1000) WHERE id::text = $1",
            )
            .bind(&state.id)
            .bind(error_text(&e))
            .bind(failures)
            .bind(wait)
            .execute(&m.db)
            .await?;
            tracing::warn!(
                user = m.user,
                provider,
                failures,
                error = error_text(&e),
                "email: index sync failed"
            );
            Err(e)
        }
    }
}

#[derive(Default)]
struct Update {
    history_id: Option<String>,
    folders: Option<Obj>,
    backfilled_at: Option<i64>,
    covered_from: Option<i64>,
    /// `Some(None)`: set to null; `None`: unchanged.
    #[allow(clippy::option_option)]
    inbox_unread: Option<Option<i32>>,
}

async fn upsert_rows(db: &PgPool, rows: &[Value]) -> Result<(), sqlx::Error> {
    for chunk in rows.chunks(200) {
        sqlx::query(
            r#"INSERT INTO email_index AS e (user_id, provider, account, message_id, thread_id, inbox, sent, drafts,
                 archive, trash, starred, unread, from_name, from_email, "to", cc, subject, snippet, received_at,
                 has_attachments, updated_at)
               SELECT r.user_id, r.provider, '', r.message_id, r.thread_id, r.inbox, r.sent, r.drafts, r.archive,
                 r.trash, r.starred, r.unread, r.from_name, r.from_email, r."to", r.cc, r.subject, r.snippet,
                 r.received_at, r.has_attachments, now()
               FROM jsonb_to_recordset($1::jsonb) AS r(user_id uuid, provider text, message_id text, thread_id text,
                 inbox bool, sent bool, drafts bool, archive bool, trash bool, starred bool, unread bool,
                 from_name text, from_email text, "to" jsonb, cc jsonb, subject text, snippet text,
                 received_at timestamptz, has_attachments bool)
               ON CONFLICT (user_id, provider, account, message_id) DO UPDATE SET
                 thread_id = excluded.thread_id, inbox = excluded.inbox, sent = excluded.sent,
                 drafts = excluded.drafts, archive = excluded.archive, trash = excluded.trash,
                 starred = excluded.starred, unread = excluded.unread, from_name = excluded.from_name,
                 from_email = excluded.from_email, "to" = excluded."to", cc = excluded.cc,
                 subject = excluded.subject, snippet = excluded.snippet, received_at = excluded.received_at,
                 has_attachments = excluded.has_attachments, updated_at = excluded.updated_at"#,
        )
        .bind(Value::Array(chunk.to_vec()).to_string())
        .execute(db)
        .await?;
    }
    Ok(())
}

async fn remove_rows(
    db: &PgPool,
    user: &str,
    provider: &str,
    ids: &[String],
) -> Result<(), sqlx::Error> {
    for chunk in ids.chunks(500) {
        sqlx::query(
            "DELETE FROM email_index WHERE user_id::text = $1 AND provider = $2 AND account = '' AND message_id = ANY($3)",
        )
        .bind(user)
        .bind(provider)
        .bind(chunk)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// `gmailMetadata`: `(found, gone)`.
async fn gmail_metadata(
    m: &Mail,
    ids: &[String],
    deadline: i64,
) -> Result<(Vec<Value>, Vec<String>), MErr> {
    let valid: Vec<String> = ids
        .iter()
        .filter(|i| GMAIL_ID.is_match(i))
        .cloned()
        .collect();
    let (mut found, mut gone) = (vec![], vec![]);
    for chunk in valid.chunks(50) {
        if now_ms() > deadline {
            return Err(MErr::other(
                "The index sync ran out of time; it continues on the next sync.",
            ));
        }
        let mut got: HashMap<String, Value> = HashMap::new();
        let paths: Vec<String> = chunk
            .iter()
            .map(|id| format!("/gmail/v1/users/me/messages/{id}?{GMAIL_INDEX_METADATA}"))
            .collect();
        if let Ok(results) = mailbox::gmail_batch(m, &paths).await {
            for (i, (status, body)) in results {
                let Some(asked) = chunk.get(i) else { continue };
                if status == 200 && body.get("id").and_then(Value::as_str) == Some(asked.as_str()) {
                    got.insert(asked.clone(), body);
                } else if status == 404 {
                    gone.push(asked.clone());
                }
            }
        }
        let rest: Vec<String> = chunk
            .iter()
            .filter(|id| !got.contains_key(*id) && !gone.contains(*id))
            .cloned()
            .collect();
        let read = super::map_limit(rest, 5, |id| async move {
            let r = m
                .gmail(
                    "GET",
                    &format!("/messages/{}?{GMAIL_INDEX_METADATA}", enc(&id)),
                    None,
                )
                .await;
            (id, r)
        })
        .await;
        for (id, r) in read {
            match r {
                Ok(v) => {
                    got.insert(id, v);
                }
                Err(e) if http_status(&e, 404) => gone.push(id),
                Err(_) => {}
            }
        }
        found.extend(chunk.iter().filter_map(|id| got.remove(id)));
    }
    Ok((found, gone))
}

async fn gmail_inbox_unread(m: &Mail) -> Option<i32> {
    let n = m
        .gmail("GET", "/labels/INBOX", None)
        .await
        .ok()?
        .get("messagesUnread")?
        .as_f64()?;
    #[allow(clippy::cast_possible_truncation)]
    n.is_finite().then_some(n as i32)
}

async fn sync_gmail(m: &Mail, s: &State, deadline: i64) -> Result<Update, MErr> {
    let (Some(_), Some(start)) = (s.backfilled_at, s.history_id.as_deref()) else {
        return gmail_backfill(m, deadline).await;
    };
    let mut records = vec![];
    let mut page_token: Option<String> = None;
    let mut history_id = start.to_owned();
    for _ in 0..GMAIL_HISTORY_PAGES {
        let path = format!(
            "/history?startHistoryId={}&maxResults=500{}",
            enc(start),
            page_token
                .as_deref()
                .map(|t| format!("&pageToken={}", enc(t)))
                .unwrap_or_default()
        );
        let res = match m.gmail("GET", &path, None).await {
            Ok(r) => r,
            Err(e) if http_status(&e, 404) => return gmail_backfill(m, deadline).await,
            Err(e) => return Err(e),
        };
        records.extend(
            res.get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        if let Some(h) = res
            .get("historyId")
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty())
        {
            h.clone_into(&mut history_id);
        }
        page_token = res
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        if page_token.is_none() {
            break;
        }
    }
    if page_token.is_some() {
        return gmail_backfill(m, deadline).await;
    }
    let (upsert, mut remove) = parse_gmail_history(&records);
    let (found, gone) = gmail_metadata(m, &upsert, deadline).await?;
    let rows: Vec<Value> = found
        .iter()
        .filter_map(|msg| gmail_index_row(&m.user, msg))
        .collect();
    upsert_rows(&m.db, &rows).await?;
    remove.extend(gone);
    remove_rows(&m.db, &m.user, "google", &remove).await?;
    Ok(Update {
        history_id: Some(history_id),
        inbox_unread: Some(gmail_inbox_unread(m).await),
        ..Update::default()
    })
}

async fn gmail_backfill(m: &Mail, deadline: i64) -> Result<Update, MErr> {
    let profile = m.gmail("GET", "/profile", None).await?;
    let Some(history_id) = profile
        .get("historyId")
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty())
    else {
        return Err(MErr::other("Gmail did not say where its history stands."));
    };
    let mut ids: Vec<String> = vec![];
    let mut page_token: Option<String> = None;
    let mut capped = false;
    loop {
        let path = format!(
            "/messages?maxResults=500&includeSpamTrash=true&q={}{}",
            enc(&format!("newer_than:{WINDOW_DAYS}d -in:spam -in:chats")),
            page_token
                .as_deref()
                .map(|t| format!("&pageToken={}", enc(t)))
                .unwrap_or_default()
        );
        let res = m.gmail("GET", &path, None).await?;
        for msg in res
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if ids.len() < GMAIL_BACKFILL_MAX {
                ids.push(
                    msg.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
        }
        page_token = res
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        if ids.len() >= GMAIL_BACKFILL_MAX && page_token.is_some() {
            capped = true;
            break;
        }
        if page_token.is_none() {
            break;
        }
    }
    let (found, _) = gmail_metadata(m, &ids, deadline).await?;
    let rows: Vec<Value> = found
        .iter()
        .filter_map(|msg| gmail_index_row(&m.user, msg))
        .collect();
    sqlx::query(
        "DELETE FROM email_index WHERE user_id::text = $1 AND provider = 'google' AND account = ''",
    )
    .bind(&m.user)
    .execute(&m.db)
    .await?;
    upsert_rows(&m.db, &rows).await?;
    let window_start = now_ms() - WINDOW_DAYS * DAY_MS;
    let oldest = rows
        .iter()
        .filter_map(|r| parse_ms(r["received_at"].as_str().unwrap_or_default()))
        .min();
    Ok(Update {
        history_id: Some(history_id.to_owned()),
        backfilled_at: Some(now_ms()),
        covered_from: Some(if capped {
            oldest.unwrap_or(window_start)
        } else {
            window_start
        }),
        inbox_unread: Some(gmail_inbox_unread(m).await),
        ..Update::default()
    })
}

#[allow(clippy::too_many_lines)]
async fn sync_graph(m: &Mail, s: &State, deadline: i64) -> Result<Update, MErr> {
    let mut folders = s.folders.clone();
    let covered = s
        .covered_from
        .unwrap_or_else(|| now_ms() - WINDOW_DAYS * DAY_MS);
    for (folder, graph) in GRAPH_FOLDERS {
        let current = folders.get(folder).cloned();
        let had_link = current
            .as_ref()
            .and_then(|c| c.get("deltaLink"))
            .is_some_and(|l| !l.is_null());
        let mut path = graph_link_path(current.as_ref().and_then(|c| c.get("deltaLink"))).unwrap_or_else(|| {
            format!(
                "/me/mailFolders/{graph}/messages/delta?$select={GRAPH_INDEX_SELECT}&$filter={}",
                enc(&format!("receivedDateTime ge {}", iso(covered)))
            )
        });
        let mut complete =
            current.as_ref().and_then(|c| c.get("complete")) == Some(&Value::Bool(true));
        for _ in 0..GRAPH_PAGES_PER_RUN {
            if now_ms() >= deadline {
                break;
            }
            let res = match m
                .call(
                    "microsoft",
                    "GET",
                    &path,
                    None,
                    Some("odata.maxpagesize=100"),
                )
                .await
            {
                Ok(r) => r,
                Err(e) if http_status(&e, 404) && !had_link => {
                    folders.insert(folder.into(), json!({ "complete": true }));
                    break;
                }
                Err(e) if http_status(&e, 410) => {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DELETE FROM email_index WHERE user_id::text = $1 AND provider = 'microsoft' AND account = '' AND {folder}"
                    )))
                    .bind(&m.user)
                    .execute(&m.db)
                    .await?;
                    folders.insert(folder.into(), json!({ "complete": false }));
                    break;
                }
                Err(e) => return Err(e),
            };
            let (mut keep, mut removed) = (vec![], vec![]);
            for entry in res
                .get("value")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(id) = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|i| !i.is_empty())
                else {
                    continue;
                };
                if entry.get("@removed").is_some_and(js_truthy) {
                    removed.push(id.to_owned());
                } else if let Some(r) = graph_index_row(&m.user, entry, folder) {
                    keep.push(r);
                }
            }
            upsert_rows(&m.db, &keep).await?;
            remove_rows(&m.db, &m.user, "microsoft", &removed).await?;
            if graph_link_path(res.get("@odata.deltaLink")).is_some() {
                folders.insert(
                    folder.into(),
                    json!({ "deltaLink": res["@odata.deltaLink"], "complete": true }),
                );
                complete = true;
                break;
            }
            let Some(next) = graph_link_path(res.get("@odata.nextLink")) else {
                return Err(MErr::other(
                    "Microsoft 365 ended a change feed without a link to continue.",
                ));
            };
            path = next;
            folders.insert(
                folder.into(),
                json!({ "deltaLink": res["@odata.nextLink"], "complete": complete }),
            );
        }
        if now_ms() >= deadline {
            break;
        }
    }
    let unread = m
        .graph("GET", "/me/mailFolders/inbox?$select=unreadItemCount", None)
        .await
        .ok()
        .and_then(|v| v.get("unreadItemCount").and_then(Value::as_f64));
    let all_read = GRAPH_FOLDERS
        .iter()
        .all(|(f, _)| folders.get(*f).and_then(|c| c.get("complete")) == Some(&Value::Bool(true)));
    #[allow(clippy::cast_possible_truncation)]
    Ok(Update {
        folders: Some(folders),
        covered_from: Some(covered),
        backfilled_at: (all_read && s.backfilled_at.is_none()).then(now_ms),
        inbox_unread: unread.map(|n| Some(n as i32)),
        ..Update::default()
    })
}

fn js_truthy(v: &Value) -> bool {
    octipus_models::js::truthy(v)
}

/// `syncDueMailIndexes`: the cron tick's share (the scheduler calls this
/// every few minutes). Returns how many mailboxes were synced.
pub(crate) async fn sync_due_mail_indexes(
    state: &Arc<AppState>,
) -> Result<usize, crate::pipeline::Failure> {
    let native = super::native(state)?;
    if !crate::routes::tool_registry::enabled_modules(native)
        .await
        .contains("inbox")
    {
        return Ok(0);
    }
    let db = native.db.clone();
    let due: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id::text, user_id::text, provider FROM email_index_state
         WHERE next_sync_at <= now() AND last_opened_at >= now() - make_interval(secs => $1::double precision / 1000)
         ORDER BY next_sync_at LIMIT $2",
    )
    .bind(ACTIVE_FOR_MS)
    .bind(SWEEP_MAX)
    .fetch_all(&db)
    .await?;
    let done = super::map_limit(due, SWEEP_PARALLEL, |(id, user, provider)| {
        let (state, db) = (Arc::clone(state), db.clone());
        async move {
            let claimed = sqlx::query(
                "UPDATE email_index_state SET next_sync_at = now() + make_interval(secs => $2::double precision / 1000)
                 WHERE id::text = $1 AND next_sync_at <= now()",
            )
            .bind(&id)
            .bind(SYNC_EVERY_MS)
            .execute(&db)
            .await
            .is_ok_and(|r| r.rows_affected() > 0);
            if !claimed {
                return false;
            }
            let Ok(m) = Mail::of(&state, &user).await else {
                return false;
            };
            if !enabled(&db, &user).await.unwrap_or(true) {
                forget(&db, &user, None).await;
                return false;
            }
            if !m.connected().await.contains(&provider.as_str()) {
                forget(&db, &user, Some(&provider)).await;
                return false;
            }
            sync(&m, &provider).await.is_ok()
        }
    })
    .await;
    Ok(done.into_iter().filter(|d| *d).count())
}

static SOON: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Mutex::default);

/// `syncMailIndexSoon`: debounced 4 s, outside the request's account choice.
pub(crate) fn sync_soon(m: &Mail) {
    let ticket = {
        let mut soon = lock(&SOON);
        let t = soon.entry(m.user.clone()).or_default();
        *t += 1;
        *t
    };
    let m = m.with_sel(None);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        {
            let mut soon = lock(&SOON);
            if soon.get(&m.user) != Some(&ticket) {
                return;
            }
            soon.remove(&m.user);
        }
        let providers: Vec<String> =
            sqlx::query_scalar("SELECT provider FROM email_index_state WHERE user_id::text = $1")
                .bind(&m.user)
                .fetch_all(&m.db)
                .await
                .unwrap_or_default();
        for p in providers {
            let _ = sync(&m, &p).await;
        }
    });
}

// ── serving ──────────────────────────────────────────────────────────────

/// `indexSearchTerms`: `None` when the provider must answer.
fn search_terms(q: Option<&str>) -> Option<Vec<String>> {
    let clean = mailbox::clean_query(q);
    if clean.is_empty() {
        return Some(vec![]);
    }
    if clean.contains([':', '"', '(', ')'])
        || clean
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| matches!(w, "OR" | "AND" | "NOT"))
    {
        return None;
    }
    Some(
        clean
            .split(' ')
            .filter(|w| !w.is_empty())
            .take(8)
            .map(str::to_owned)
            .collect(),
    )
}

/// `indexPage`: `None` when the request is better answered live.
async fn index_page(
    m: &Mail,
    provider: &str,
    s: &State,
    o: &ListOptions,
    after: Option<&(i64, String)>,
) -> Result<Option<Value>, MErr> {
    let Some(terms) = search_terms(o.q.as_deref()) else {
        return Ok(None);
    };
    let Some(covered) = s.covered_from else {
        return Ok(None);
    };
    let likes: Vec<String> = terms
        .iter()
        .map(|t| {
            format!(
                "%{}%",
                t.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        })
        .collect();
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        r#"SELECT json_build_object('id', message_id, 'threadId', thread_id, 'fromName', from_name,
             'fromEmail', from_email, 'to', "to", 'subject', subject, 'snippet', snippet,
             'receivedAt', to_char(received_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
             'unread', unread, 'starred', starred, 'hasAttachments', has_attachments)::text
           FROM email_index
           WHERE user_id::text = $1 AND provider = $2 AND account = '' AND {} AND received_at >= to_timestamp($3::double precision / 1000)
             AND ($4::bool OR NOT trash) AND (NOT $5 OR unread)
             AND (SELECT bool_and(subject ILIKE t OR from_email ILIKE t OR from_name ILIKE t OR snippet ILIKE t)
                  FROM unnest($6::text[]) AS t) IS NOT FALSE
             AND ($7::double precision IS NULL OR received_at < to_timestamp($7 / 1000)
                  OR (received_at = to_timestamp($7 / 1000) AND message_id < $8))
           ORDER BY received_at DESC, message_id DESC LIMIT $9"#,
        match o.folder.as_str() {
            f @ ("inbox" | "sent" | "drafts" | "archive" | "trash" | "starred") => f,
            _ => "inbox",
        }
    )))
    .bind(&m.user)
    .bind(provider)
    .bind(covered)
    .bind(o.folder != "starred")
    .bind(o.unread)
    .bind(&likes)
    .bind(after.map(|a| a.0))
    .bind(after.map(|a| a.1.clone()))
    .bind(i64::try_from(o.limit + 1).unwrap_or(51))
    .fetch_all(&m.db)
    .await?;
    let rows: Vec<Value> = rows
        .iter()
        .filter_map(|t| serde_json::from_str(t).ok())
        .collect();
    let more = rows.len() > o.limit;
    let page: Vec<Value> = rows.into_iter().take(o.limit).collect();
    let next = match page.last() {
        Some(last) if more => index_token(
            parse_ms(last["receivedAt"].as_str().unwrap_or_default()).unwrap_or(0),
            last["id"].as_str().unwrap_or_default(),
        ),
        _ => live_token(covered, None),
    };
    let wants_count = o.folder == "inbox" && after.is_none() && terms.is_empty();
    let mut out = Obj::new();
    out.insert("provider".into(), provider.into());
    out.insert(
        "items".into(),
        page.iter()
            .map(|r| index_item(r, provider))
            .collect::<Vec<_>>()
            .into(),
    );
    out.insert("nextPageToken".into(), next.into());
    if wants_count && let Some(n) = s.inbox_unread {
        out.insert("unreadCount".into(), n.into());
    }
    Ok(Some(Value::Object(out)))
}

/// `indexItem`.
fn index_item(r: &Value, provider: &str) -> Value {
    let mut o = Obj::new();
    o.insert("id".into(), r["id"].clone());
    if r["threadId"].as_str().is_some_and(|t| !t.is_empty()) {
        o.insert("threadId".into(), r["threadId"].clone());
    }
    o.insert("provider".into(), provider.into());
    let mut from = Obj::new();
    if let Some(n) = r["fromName"].as_str().filter(|n| !n.is_empty()) {
        from.insert("name".into(), n.into());
    }
    from.insert("email".into(), r["fromEmail"].clone());
    o.insert("from".into(), Value::Object(from));
    if r["to"].as_array().is_some_and(|a| !a.is_empty()) {
        o.insert("to".into(), r["to"].clone());
    }
    for k in ["subject", "snippet", "receivedAt", "unread", "starred"] {
        o.insert(k.into(), r[k].clone());
    }
    if !r["hasAttachments"].is_null() {
        o.insert("hasAttachments".into(), r["hasAttachments"].clone());
    }
    Value::Object(o)
}

/// `listWithIndex`.
pub(crate) async fn list_with_index(
    m: &Mail,
    provider: &str,
    o: ListOptions,
    fresh: bool,
) -> Result<Value, MErr> {
    if m.selected(provider).is_some() {
        return mailbox::list_live(m, provider, &o, fresh).await;
    }
    let token = o.page_token.clone().filter(|t| !t.is_empty());
    if let Some(t) = token.as_deref().filter(|t| t.starts_with(LIVE_TOKEN)) {
        let Some((before, inner)) = parse_live_token(t) else {
            return Err(MErr::mailbox("Invalid page token."));
        };
        let live = ListOptions {
            page_token: inner,
            before: Some(before),
            ..o
        };
        let mut page = mailbox::list_live(m, provider, &live, fresh).await?;
        if let Some(obj) = page.as_object_mut() {
            match obj
                .get("nextPageToken")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                Some(n) => {
                    obj.insert("nextPageToken".into(), live_token(before, Some(&n)).into());
                }
                None => {
                    obj.remove("nextPageToken");
                }
            }
        }
        return Ok(page);
    }
    let is_index_token = token.as_deref().is_some_and(|t| t.starts_with(INDEX_TOKEN));
    if !octipus_models::js::trim(o.q.as_deref().unwrap_or_default()).is_empty() && !is_index_token {
        return match mailbox::list_live(m, provider, &o, fresh).await {
            Ok(v) => Ok(v),
            Err(e) => match search_fallback(m, provider, &o).await {
                Some(v) => Ok(v),
                None => Err(e),
            },
        };
    }
    if enabled(&m.db, &m.user).await.unwrap_or(false) {
        let served: Result<Option<Value>, MErr> = async {
            note_opened(m, provider).await?;
            if fresh {
                let _ = tokio::time::timeout(Duration::from_secs(8), sync(m, provider)).await;
            }
            let state = state_of(&m.db, &m.user, provider).await?;
            let after = token
                .as_deref()
                .filter(|_| is_index_token)
                .and_then(parse_index_token);
            if let Some(s) = state
                && (after.is_some() || (token.is_none() && is_fresh(&s, &o.folder, now_ms())))
            {
                return index_page(m, provider, &s, &o, after.as_ref()).await;
            }
            Ok(None)
        }
        .await;
        match served {
            Ok(Some(v)) => return Ok(v),
            Ok(None) => {}
            Err(e) => tracing::warn!(
                user = m.user,
                provider,
                error = error_text(&e),
                "email: index unavailable; reading live"
            ),
        }
    }
    let live = ListOptions {
        page_token: if is_index_token { None } else { token },
        ..o
    };
    mailbox::list_live(m, provider, &live, fresh).await
}

async fn search_fallback(m: &Mail, provider: &str, o: &ListOptions) -> Option<Value> {
    if !enabled(&m.db, &m.user).await.ok()? {
        return None;
    }
    let s = state_of(&m.db, &m.user, provider).await.ok()??;
    if !is_fresh(&s, &o.folder, now_ms()) {
        return None;
    }
    let mut page = index_page(m, provider, &s, o, None).await.ok()??;
    if let Some(obj) = page.as_object_mut()
        && !obj
            .get("nextPageToken")
            .and_then(Value::as_str)
            .is_some_and(|t| t.starts_with(INDEX_TOKEN))
    {
        obj.remove("nextPageToken");
    }
    Some(page)
}

// ── changes made here ────────────────────────────────────────────────────

/// `applyIndexAction`.
pub(crate) async fn apply_action(
    m: &Mail,
    provider: &str,
    ids: &[String],
    action: &str,
) -> Result<(), MErr> {
    if ids.is_empty() || m.selected(provider).is_some() {
        return Ok(());
    }
    let before: Vec<(bool, bool)> = sqlx::query_as(
        "SELECT inbox, unread FROM email_index WHERE user_id::text = $1 AND provider = $2 AND account = '' AND message_id = ANY($3)",
    )
    .bind(&m.user)
    .bind(provider)
    .bind(ids)
    .fetch_all(&m.db)
    .await?;
    let count = |f: &dyn Fn(bool, bool) -> bool| {
        i32::try_from(before.iter().filter(|(i, u)| f(*i, *u)).count()).unwrap_or(0)
    };
    let delta = match action {
        "read" | "archive" | "trash" => -count(&|i, u| i && u),
        "unread" => count(&|i, u| i && !u),
        "unarchive" => count(&|i, u| !i && u),
        _ => 0,
    };
    let moves = matches!(action, "archive" | "unarchive" | "trash" | "untrash");
    let set = if moves && provider == "microsoft" {
        None
    } else {
        Some(match action {
            "read" => "unread = false",
            "unread" => "unread = true",
            "star" => "starred = true",
            "unstar" => "starred = false",
            "archive" => "inbox = false, archive = NOT (sent OR drafts OR trash)",
            "unarchive" => "inbox = true, archive = false",
            "trash" => "trash = true, inbox = false, archive = false",
            _ => "trash = false",
        })
    };
    let sql = match set {
        None => "DELETE FROM email_index".to_owned(),
        Some(s) => format!("UPDATE email_index SET {s}, updated_at = now()"),
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "{sql} WHERE user_id::text = $1 AND provider = $2 AND account = '' AND message_id = ANY($3)"
    )))
    .bind(&m.user)
    .bind(provider)
    .bind(ids)
    .execute(&m.db)
    .await?;
    if delta != 0 {
        sqlx::query(
            "UPDATE email_index_state SET inbox_unread = GREATEST(0, COALESCE(inbox_unread, 0) + $3)
             WHERE user_id::text = $1 AND provider = $2 AND account = ''",
        )
        .bind(&m.user)
        .bind(provider)
        .bind(delta)
        .execute(&m.db)
        .await?;
    }
    sync_soon(m);
    Ok(())
}

// ── the owner's choice ───────────────────────────────────────────────────

/// `forgetMailIndex`.
pub(crate) async fn forget(db: &PgPool, user: &str, provider: Option<&str>) {
    for table in ["email_index", "email_index_state"] {
        let done = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE user_id::text = $1 AND ($2::text IS NULL OR provider = $2)"
        )))
        .bind(user)
        .bind(provider)
        .execute(db)
        .await;
        if let Err(e) = done {
            tracing::warn!(%e, user, "email: index rows not deleted");
        }
    }
    let prefix = format!("{user}\n");
    lock(&OPENED).retain(|k, _| !k.starts_with(&prefix));
}

/// `mailIndexStatus`.
pub(crate) async fn status(db: &PgPool, user: &str) -> Result<Value, sqlx::Error> {
    if !enabled(db, user).await? {
        return Ok(json!({ "enabled": false, "mailboxes": [] }));
    }
    let rows: Vec<StateRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {STATE_COLS} FROM email_index_state WHERE user_id::text = $1"
    )))
    .bind(user)
    .fetch_all(db)
    .await?;
    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT provider, count(*)::bigint FROM email_index WHERE user_id::text = $1 GROUP BY provider",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let now = now_ms();
    let mailboxes: Vec<Value> = rows
        .into_iter()
        .map(state_of_row)
        .map(|s| {
            let status = if s.backfilled_at.is_none() {
                if s.last_error.is_some() {
                    "error"
                } else {
                    "building"
                }
            } else if s.last_error.is_some() {
                "error"
            } else if is_fresh(&s, "inbox", now) {
                "ready"
            } else {
                "stale"
            };
            json!({
                "provider": s.provider, "status": status,
                "messages": counts.iter().find(|(p, _)| *p == s.provider).map_or(0, |(_, n)| *n),
                "coveredFrom": s.covered_from.map(iso), "lastSyncAt": s.last_sync_at.map(iso),
                "lastError": s.last_error,
            })
        })
        .collect();
    Ok(json!({ "enabled": true, "mailboxes": mailboxes }))
}

/// `setMailIndexEnabled`.
pub(crate) async fn set_enabled(db: &PgPool, user: &str, on: bool) -> Result<Value, MErr> {
    let Some(mut prefs) = super::preferences(db, user).await? else {
        return Err(MErr::other("User not found"));
    };
    prefs.remove("emailIndex");
    if !on {
        prefs.insert("emailIndex".into(), false.into());
    }
    super::save_preferences(db, user, prefs).await?;
    if !on {
        forget(db, user, None).await;
    }
    Ok(status(db, user).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_history_and_terms() {
        let t = index_token(1_700_000_000_000, "abc");
        assert_eq!(
            parse_index_token(&t),
            Some((1_700_000_000_000, "abc".into()))
        );
        let l = live_token(1_700_000_000_000, Some("p"));
        assert_eq!(
            parse_live_token(&l),
            Some((1_700_000_000_000, Some("p".into())))
        );
        let h = vec![
            json!({ "messagesAdded": [{ "message": { "id": "a" } }] }),
            json!({ "messagesDeleted": [{ "message": { "id": "a" } }], "labelsAdded": [{ "message": { "id": "b" } }] }),
        ];
        assert_eq!(
            parse_gmail_history(&h),
            (vec!["b".to_owned()], vec!["a".to_owned()])
        );
        assert_eq!(search_terms(Some("from:x")), None);
        assert_eq!(search_terms(Some("a OR b")), None);
        assert_eq!(
            search_terms(Some(" x  y ")),
            Some(vec!["x".into(), "y".into()])
        );
        assert_eq!(
            graph_link_path(Some(&json!(
                "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=z"
            )))
            .as_deref(),
            Some("/me/mailFolders/inbox/messages/delta?$deltatoken=z")
        );
    }
}
