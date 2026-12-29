//! The 41 handlers: routes/email.ts, email-mailbox.ts, email-compose.ts,
//! email-imap.ts and email-index.ts, schema checks first (422), then the
//! sign-in and account choice (401, 400), then the work.

// One handler per Node route, each following its route step by step.
#![allow(
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::items_after_statements,
    clippy::type_complexity,
    clippy::option_option
)]

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt as _;
use octipus_models::content::Content;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::imap::{self, Scope};
use super::mailbox::{self, BATCH_ACTIONS, FOLDERS, ListOptions};
use super::send::{self, Ref, Send};
use super::{
    MErr, Mail, Obj, address_schema, as_compose, as_mailbox, as400, body_obj, cut, enter, err,
    handled, index, invalid, loose_body, opt_body, opt_bool, opt_int, opt_literal, opt_str, param,
    query, req_str, snooze, triage, unauthenticated,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

type Out = Result<Reply, Failure>;
type St = State<Arc<AppState>>;
type Who = Extension<Principal>;

/// `withMailboxAccount` + the sign-in check.
macro_rules! mail {
    ($state:expr, $p:expr, $raw:expr, $body:expr) => {
        match enter(&$state, &$p, $raw.as_deref(), &$body).await? {
            Ok(m) => m,
            Err(r) => return Ok(r),
        }
    };
}

/// A plain sign-in check (routes not wrapped in `withMailboxAccount`).
macro_rules! plain {
    ($state:expr, $p:expr) => {{
        let Some(u) = $p.user.as_ref() else {
            return Ok(unauthenticated());
        };
        Mail::of(&$state, &u.id).await?
    }};
}

fn id_param(id: &str, min: usize, max: usize) -> Result<(), Failure> {
    let n = octipus_models::js::utf16_len(id);
    if (min..=max).contains(&n) {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// `?provider=` as a `t.Optional(t.Union([google, microsoft]))` query key.
fn provider_query(q: &HashMap<String, String>) -> Result<Option<String>, Failure> {
    match q.get("provider") {
        None => Ok(None),
        Some(p) if p == "google" || p == "microsoft" => Ok(Some(p.clone())),
        Some(_) => Err(invalid()),
    }
}

/// `mailboxOf(userId, request)`: the `?provider=` mailbox, else the default one.
async fn mailbox_of(m: &Mail, raw: Option<&str>) -> Result<Option<&'static str>, MErr> {
    m.resolve_provider(param(raw, "provider").as_deref()).await
}

const NO_MAILBOX: &str = "No mailbox connected";

fn no_mailbox() -> Reply {
    err(StatusCode::BAD_REQUEST, NO_MAILBOX)
}

// ── accounts, categories, index ──────────────────────────────────────────

pub(crate) async fn accounts(State(state): St, Extension(p): Who) -> Out {
    let m = plain!(state, p);
    Ok(Reply::ok(mailbox::list_accounts(&m).await))
}

pub(crate) async fn categories(State(state): St, Extension(p): Who) -> Out {
    let m = plain!(state, p);
    Ok(Reply::ok(json!({
        "categories": triage::categories(&m.db, &m.user).await?,
        "defaults": triage::default_categories(),
    })))
}

pub(crate) async fn put_categories(State(state): St, Extension(p): Who, bytes: Bytes) -> Out {
    let m = plain!(state, p);
    let body = loose_body(&bytes);
    let raw = body.get("categories");
    if raw == Some(&Value::Null) {
        let c = triage::set_categories(&m.db, &m.user, None)
            .await
            .map_err(|e| Failure::internal(e.msg()))?;
        return Ok(Reply::ok(json!({ "categories": c })));
    }
    match triage::validate_categories(raw) {
        Err(e) => Ok(err(StatusCode::BAD_REQUEST, &e)),
        Ok(c) => {
            let c = triage::set_categories(&m.db, &m.user, Some(c))
                .await
                .map_err(|e| Failure::internal(e.msg()))?;
            Ok(Reply::ok(json!({ "categories": c })))
        }
    }
}

pub(crate) async fn index_status(State(state): St, Extension(p): Who) -> Out {
    let m = plain!(state, p);
    Ok(Reply::ok(index::status(&m.db, &m.user).await?))
}

pub(crate) async fn put_index(State(state): St, Extension(p): Who, bytes: Bytes) -> Out {
    let b = body_obj(&bytes)?;
    let on = opt_bool(&b, "enabled")?.ok_or_else(invalid)?;
    let m = plain!(state, p);
    index::set_enabled(&m.db, &m.user, on)
        .await
        .map(Reply::ok)
        .map_err(|e| Failure::internal(e.msg()))
}

// ── routes/email.ts ──────────────────────────────────────────────────────

pub(crate) async fn inbox(State(state): St, Extension(p): Who, RawQuery(raw): RawQuery) -> Out {
    let q = query(
        raw.as_deref(),
        &[("limit", usize::MAX), ("pageToken", usize::MAX)],
    )?;
    let m = mail!(state, p, raw, Obj::new());
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let limit = q
        .get("limit")
        .and_then(|l| octipus_models::js::string_to_number(l))
        .filter(|n| *n != 0.0 && n.is_finite())
        .unwrap_or(20.0)
        .clamp(1.0, 50.0) as usize;
    let page = q
        .get("pageToken")
        .filter(|t| !t.is_empty())
        .map(String::as_str);
    let mut inbox = match mailbox::get_inbox(&m, limit, page).await {
        Ok(v) => v,
        Err(e) => return Ok(as400(&e)),
    };
    let (Some(provider), Some(items)) = (
        inbox["provider"].as_str().map(str::to_owned),
        inbox["items"].as_array().cloned(),
    ) else {
        return Ok(Reply::ok(inbox));
    };
    if items.is_empty() {
        return Ok(Reply::ok(inbox));
    }
    inbox["items"] = triage::with_stored(&m, &m.key(&provider), items, &Obj::new())
        .await
        .into();
    Ok(Reply::ok(inbox))
}

/// The single-message routes of routes/email.ts: the mailbox, else 400.
macro_rules! provider {
    ($m:expr, $raw:expr) => {
        match mailbox_of(&$m, $raw.as_deref()).await {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(no_mailbox()),
            Err(e) => return Ok(as400(&e)),
        }
    };
}

macro_rules! or400 {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return Ok(as400(&e)),
        }
    };
}

pub(crate) async fn mark_read(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Out {
    let m = mail!(state, p, raw, Obj::new());
    let provider = provider!(m, raw);
    Ok(Reply::ok(or400!(
        mailbox::mark_read(&m, provider, &id).await
    )))
}

pub(crate) async fn reply_options(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let m = mail!(state, p, raw, loose_body(&bytes));
    let provider = provider!(m, raw);
    let msg = or400!(mailbox::read_message(&m, provider, &id).await);
    Ok(Reply::ok(
        json!({ "options": or400!(triage::reply_options(&m, &msg).await) }),
    ))
}

pub(crate) async fn message(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Out {
    let m = mail!(state, p, raw, Obj::new());
    let provider = provider!(m, raw);
    Ok(Reply::ok(or400!(
        mailbox::read_message(&m, provider, &id).await
    )))
}

pub(crate) async fn summarize(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let m = mail!(state, p, raw, loose_body(&bytes));
    let provider = provider!(m, raw);
    let msg = or400!(mailbox::read_message(&m, provider, &id).await);
    Ok(Reply::ok(
        json!({ "summary": or400!(triage::summarize(&m, &msg).await) }),
    ))
}

pub(crate) async fn draft(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    let instruction = opt_str(&b, "instruction", 0, usize::MAX)?.map(str::to_owned);
    let m = mail!(state, p, raw, b);
    let provider = provider!(m, raw);
    let msg = or400!(mailbox::read_message(&m, provider, &id).await);
    Ok(Reply::ok(or400!(
        triage::draft(&m, &msg, instruction.as_deref()).await
    )))
}

/// `normalizeTaskTitle`.
fn task_title(raw: &str) -> String {
    let t = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let t = octipus_models::js::trim(&t).to_owned();
    if octipus_models::js::utf16_len(&t) > 200 {
        format!("{}…", cut(&t, 199))
    } else {
        t
    }
}

/// `createTasksFromSource(principal, 'email', [emailToTask(message)])`: the task's `{ id, title, priority }`.
async fn email_task(db: &sqlx::PgPool, p: &Principal, msg: &Value) -> Result<Value, MErr> {
    let user = p.user.as_ref().map(|u| u.id.clone()).unwrap_or_default();
    let ws = match &p.workspace {
        Some(Workspace::Personal { id }) => Some(id.clone()),
        Some(Workspace::Shared { id, role, .. }) => {
            if role != "owner" && role != "editor" {
                return Err(MErr::other(format!(
                    "Your role ({role}) cannot write in this space"
                )));
            }
            Some(id.clone())
        }
        None => None,
    };
    let subject = msg["subject"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("(no subject)");
    let title = task_title(subject);
    let from = &msg["from"];
    let email = from["email"].as_str().unwrap_or_default();
    let sender = match from["name"].as_str().filter(|n| !n.is_empty()) {
        Some(n) => format!("{n} <{email}>"),
        None => email.to_owned(),
    };
    let mut lines = vec![format!("From: {sender}")];
    if let Some(at) = msg["receivedAt"].as_str().filter(|a| !a.is_empty()) {
        lines.push(format!("Received: {at}"));
    }
    if let Some(s) = msg["snippet"]
        .as_str()
        .map(octipus_models::js::trim)
        .filter(|s| !s.is_empty())
    {
        lines.extend([String::new(), cut(s, 4000).to_owned()]);
    }
    let priority = match msg.pointer("/triage/priority").and_then(Value::as_str) {
        Some("high") => 3,
        Some("low") => 0,
        _ => 1,
    };
    let message_id = msg["id"].as_str().unwrap_or_default();
    let source_ref = json!({ "messageId": message_id, "label": title });
    let h =
        Sha256::digest(json!([user, ws, "email", message_id, title.to_lowercase()]).to_string());
    let h = triage::hex(&h);
    let id = format!(
        "{}-{}-5{}-a{}-{}",
        &h[..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    );
    let notes = lines.join("\n");
    let created: Option<(String, String, i32)> = sqlx::query_as(
        "INSERT INTO tasks (id, user_id, workspace_id, title, notes, priority, category, source, source_ref)
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, 'Email', 'email', $7::jsonb)
         ON CONFLICT (id) DO NOTHING RETURNING id::text, title, priority",
    )
    .bind(&id)
    .bind(&user)
    .bind(ws.as_deref())
    .bind(&title)
    .bind(&notes)
    .bind(priority)
    .bind(source_ref.to_string())
    .fetch_optional(db)
    .await?;
    let (task_id, name, prio) = match created {
        Some(row) => {
            let details = json!({
                "taskId": row.0, "op": "create",
                "change": ["title", "notes", "priority", "category", "source", "sourceRef"],
                "actor": { "kind": "system", "id": "email" }, "runId": null,
            });
            let audited = sqlx::query(
                "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
                 VALUES ($1::uuid, 'task_mutated', 'task', $2, NULL, $3::jsonb)",
            )
            .bind(&user)
            .bind(&row.0)
            .bind(details.to_string())
            .execute(db)
            .await;
            if let Err(e) = audited {
                tracing::warn!(%e, task_id = row.0, op = "create", "Task audit write failed — mutation kept");
            }
            row
        }
        None => {
            sqlx::query_as("SELECT id::text, title, priority FROM tasks WHERE id = $1::uuid")
                .bind(&id)
                .fetch_one(db)
                .await?
        }
    };
    Ok(json!({ "id": task_id, "title": name, "priority": prio }))
}

pub(crate) async fn task(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let m = mail!(state, p, raw, loose_body(&bytes));
    let provider = provider!(m, raw);
    let msg = or400!(mailbox::read_message(&m, provider, &id).await);
    let t = or400!(email_task(&m.db, &p, &msg).await);
    handled(
        &m.db,
        &m.user,
        provider,
        &[id],
        "task",
        "Handled in the inbox page",
        t["id"].as_str(),
    );
    Ok(Reply::ok(json!({ "task": t })))
}

pub(crate) async fn unarchive(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let m = mail!(state, p, raw, loose_body(&bytes));
    let provider = provider!(m, raw);
    Ok(Reply::ok(or400!(
        mailbox::archive(&m, provider, &id, true).await
    )))
}

pub(crate) async fn archive(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let m = mail!(state, p, raw, loose_body(&bytes));
    let provider = provider!(m, raw);
    let done = or400!(mailbox::archive(&m, provider, &id, false).await);
    handled(
        &m.db,
        &m.user,
        provider,
        &[id],
        "archived",
        "Handled in the inbox page",
        None,
    );
    Ok(Reply::ok(done))
}

pub(crate) async fn save_draft(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    let text = req_str(&b, "body", 1, 100_000)?.to_owned();
    let m = mail!(state, p, raw, b);
    let provider = provider!(m, raw);
    let draft = or400!(send::save_reply_draft(&m, provider, &id, &text).await);
    handled(
        &m.db,
        &m.user,
        provider,
        &[id],
        "drafted",
        "Handled in the inbox page",
        None,
    );
    let mut out = json!({ "saved": true });
    if let (Some(o), Value::Object(d)) = (out.as_object_mut(), draft) {
        o.extend(d);
    }
    Ok(Reply::ok(out))
}

/// The `/send` body schema: the attachment refs.
fn attachment_refs(b: &Obj) -> Result<Vec<Ref>, Failure> {
    let Some(v) = b.get("attachments") else {
        return Ok(vec![]);
    };
    let Value::Array(a) = v else {
        return Err(invalid());
    };
    if a.len() > 40 {
        return Err(invalid());
    }
    a.iter()
        .map(|r| {
            let Value::Object(o) = r else {
                return Err(invalid());
            };
            if let Ok(Some(u)) = opt_str(o, "upload", 1, 64) {
                return Ok(Ref::Upload(u.to_owned()));
            }
            let Some(Value::Object(f)) = o.get("forward") else {
                return Err(invalid());
            };
            Ok(Ref::Forward(
                req_str(f, "messageId", 1, 1024)?.to_owned(),
                req_str(f, "attachmentId", 1, 1024)?.to_owned(),
            ))
        })
        .collect()
}

pub(crate) async fn send(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    let to = req_str(&b, "to", 1, 8000)?.to_owned();
    let cc = opt_str(&b, "cc", 0, 8000)?.map(str::to_owned);
    let bcc = opt_str(&b, "bcc", 0, 8000)?.map(str::to_owned);
    let provider = opt_literal(&b, "provider", &["google", "microsoft"])?.map(str::to_owned);
    opt_str(&b, "account", 0, 320)?;
    let subject = req_str(&b, "subject", 0, 998)?.to_owned();
    let text = req_str(&b, "body", 1, 100_000)?.to_owned();
    let confirm = opt_bool(&b, "confirm")?;
    let reply_to = opt_str(&b, "replyTo", 1, 256)?.map(str::to_owned);
    let rich = opt_literal(&b, "format", &["plain", "rich"])? == Some("rich");
    let original_at = opt_int(&b, "originalAt", 0, 100_000)?;
    let refs = attachment_refs(&b)?;
    let m = mail!(state, p, raw, b);
    if confirm != Some(true) {
        return Ok(Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "Sending requires explicit confirmation", "requiresConfirmation": true }),
        ));
    }
    let provider = match m.resolve_provider(provider.as_deref()).await {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(no_mailbox()),
        Err(e) => return Ok(as400(&e)),
    };
    if refs.len() > send::MAX_ATTACHMENTS {
        return Ok(err(
            StatusCode::BAD_REQUEST,
            &format!("At most {} attachments per message.", send::MAX_ATTACHMENTS),
        ));
    }
    let (files, uploads) = or400!(send::resolve_attachments(&m, provider, &refs).await);
    let (body, html) = send::compose_parts(&text, rich, original_at);
    let sent = or400!(
        send::send_reply(
            &m,
            provider,
            Send {
                to,
                cc,
                bcc,
                subject,
                body,
                html,
                attachments: files,
                reply_to: reply_to.clone()
            }
        )
        .await
    );
    send::drop_uploads(&m.user, &uploads);
    if let Some(r) = reply_to {
        handled(
            &m.db,
            &m.user,
            provider,
            &[r],
            "replied",
            "Handled in the inbox page",
            None,
        );
    }
    Ok(Reply::ok(sent))
}

/// A `triageItem` row (`id` checked by the caller's schema).
fn triage_item(v: &Value) -> Result<Value, Failure> {
    let Value::Object(o) = v else {
        return Err(invalid());
    };
    address_schema(o.get("from"))?;
    req_str(o, "subject", 0, 2000)?;
    req_str(o, "snippet", 0, 2000)?;
    Ok(v.clone())
}

/// `items` of the triage bodies; `extra` names the optional `mailbox` key.
fn triage_items(b: &Obj, mailbox_key: bool) -> Result<Option<Vec<Value>>, Failure> {
    let Some(v) = b.get("items") else {
        return Ok(None);
    };
    let Value::Array(a) = v else {
        return Err(invalid());
    };
    if a.len() > 500 {
        return Err(invalid());
    }
    a.iter()
        .map(|it| {
            let o = it.as_object().ok_or_else(invalid)?;
            req_str(o, "id", 1, 256)?;
            if mailbox_key {
                opt_str(o, "mailbox", 0, 400)?;
            }
            triage_item(it)
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

pub(crate) async fn triage(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = opt_body(&bytes)?;
    let items = triage_items(&b, false)?;
    let auto_archive = opt_bool(&b, "autoArchive")?;
    let apply_labels = opt_bool(&b, "applyLabels")?;
    let m = mail!(state, p, raw, b);
    let provider = provider!(m, raw);
    let items: Vec<Value> = match items {
        Some(items) => items
            .into_iter()
            .map(|mut it| {
                it["provider"] = provider.into();
                it["receivedAt"] = "".into();
                it["unread"] = false.into();
                it
            })
            .collect(),
        None => or400!(mailbox::get_inbox(&m, 30, None).await)["items"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
    };
    let settings = or400!(
        triage::get_settings(&m.db, &m.user)
            .await
            .map_err(MErr::from)
    )["settings"]
        .clone();
    let instructions = settings["instructions"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let result = or400!(
        triage::triage_inbox(
            &m,
            &m.key(provider),
            &items,
            &instructions,
            None,
            &|_, _| {}
        )
        .await
    );
    let (mut labeled, mut label_error) = (0, None);
    if apply_labels == Some(true) {
        match triage::apply_category_labels(&m, provider, &result).await {
            Ok(n) => labeled = n,
            Err(e) => label_error = Some(e.msg().to_owned()),
        }
    }
    let cats: Vec<String> = settings["archiveCategories"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let archived = if auto_archive == Some(true) {
        triage::auto_archive(&m, provider, &result, &cats).await
    } else {
        vec![]
    };
    let mut out = json!({ "triage": result, "archived": archived, "labeled": labeled });
    if let Some(e) = label_error {
        out["labelError"] = e.into();
    }
    Ok(Reply::ok(out))
}

pub(crate) async fn review(State(state): St, Extension(p): Who, RawQuery(raw): RawQuery) -> Out {
    let m = mail!(state, p, raw, Obj::new());
    let mut out = triage::review(&m.db, &m.user).await?;
    out["progress"] = triage::backlog_progress(&m.user);
    Ok(Reply::ok(out))
}

const PRIORITIES: [&str; 3] = ["low", "normal", "high"];

pub(crate) async fn label(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    id_param(&id, 1, 256)?;
    let b = body_obj(&bytes)?;
    let priority = opt_literal(&b, "priority", &PRIORITIES)?
        .ok_or_else(invalid)?
        .to_owned();
    let category = req_str(&b, "category", 1, 100)?.to_owned();
    let item = b.get("item").map(triage_item).transpose()?;
    let m = mail!(state, p, raw, b);
    if !triage::categories(&m.db, &m.user)
        .await?
        .contains_key(&category)
    {
        return Ok(err(
            StatusCode::BAD_REQUEST,
            &format!("Unknown category: {category}"),
        ));
    }
    let provider = mailbox_of(&m, raw.as_deref()).await.ok().flatten();
    if let (Some(mut item), Some(provider)) = (item, provider) {
        item["id"] = id.into();
        item["provider"] = provider.into();
        triage::upsert_user_label(
            &m.db,
            &m.user,
            &m.key(provider),
            &item,
            &priority,
            &category,
        )
        .await?;
        return Ok(Reply::ok(json!({ "ok": true })));
    }
    let key = provider.map(|p| m.key(p));
    if !triage::set_user_label(&m, &id, &priority, &category, key.as_deref()).await? {
        return Ok(err(
            StatusCode::NOT_FOUND,
            "Triage has not seen this mail yet",
        ));
    }
    Ok(Reply::ok(json!({ "ok": true })))
}

pub(crate) async fn backlog(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    let model = req_str(&b, "model", 1, 200)?.to_owned();
    let limit = opt_int(&b, "limit", 1, 2000)?.ok_or_else(invalid)?;
    let m = mail!(state, p, raw, b);
    if !matches!(mailbox_of(&m, raw.as_deref()).await, Ok(Some(_))) {
        return Ok(no_mailbox());
    }
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    match triage::start_backlog(&m, &model, limit as usize).await {
        Ok(()) => Ok(Reply::ok(
            json!({ "started": true, "progress": triage::backlog_progress(&m.user) }),
        )),
        Err(e) => Ok(as400(&e)),
    }
}

pub(crate) async fn settings(State(state): St, Extension(p): Who, RawQuery(raw): RawQuery) -> Out {
    let m = mail!(state, p, raw, Obj::new());
    Ok(Reply::ok(triage::get_settings(&m.db, &m.user).await?))
}

pub(crate) async fn put_settings(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    opt_literal(&b, "scope", &triage::SCOPES)?;
    for k in ["applyLabels", "autoArchive", "skipDialog", "auto"] {
        opt_bool(&b, k)?;
    }
    opt_str(&b, "instructions", 0, 1000)?;
    if let Some(v) = b.get("archiveCategories") {
        let a = v.as_array().ok_or_else(invalid)?;
        if a.len() > 21
            || a.iter().any(|c| {
                c.as_str()
                    .is_none_or(|s| octipus_models::js::utf16_len(s) > 32)
            })
        {
            return Err(invalid());
        }
    }
    let patch: Obj = [
        "scope",
        "applyLabels",
        "autoArchive",
        "archiveCategories",
        "instructions",
        "skipDialog",
        "auto",
    ]
    .iter()
    .filter_map(|k| b.get(*k).map(|v| ((*k).to_owned(), v.clone())))
    .collect();
    let m = mail!(state, p, raw, b);
    let s = triage::set_settings(&m.db, &m.user, &patch)
        .await
        .map_err(|e| Failure::internal(e.msg()))?;
    Ok(Reply::ok(json!({ "settings": s, "saved": true })))
}

pub(crate) async fn preview(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    let Some(Value::Array(rows)) = b.get("items").cloned() else {
        return Err(invalid());
    };
    if rows.len() > 500 {
        return Err(invalid());
    }
    for r in &rows {
        let o = r.as_object().ok_or_else(invalid)?;
        req_str(o, "id", 1, 256)?;
        opt_bool(o, "unread")?.ok_or_else(invalid)?;
        opt_str(o, "mailbox", 0, 400)?;
    }
    let m = mail!(state, p, raw, b);
    let scope = Scope::of(&p).ok_or_else(|| Failure::internal("no user"))?;
    let r: Result<Value, MErr> = async {
        let fallback =
            triage::fallback_mailbox(&m, &scope, param(raw.as_deref(), "provider").as_deref())
                .await?;
        let mut keys: Vec<(String, (String, Option<Option<super::Sel>>))> = vec![];
        for it in &rows {
            if let Some(k) = it["mailbox"].as_str()
                && !keys.iter().any(|(x, _)| x == k)
            {
                let checked = triage::check_source(&m, &scope, k).await?;
                keys.push((k.to_owned(), checked));
            }
        }
        let main = fallback
            .as_ref()
            .map(|f| f.1.clone())
            .or_else(|| keys.first().map(|(_, c)| c.0.clone()));
        let Some(main) =
            main.filter(|_| fallback.is_some() || rows.iter().all(|it| it["mailbox"].is_string()))
        else {
            return Err(MErr::other(NO_MAILBOX));
        };
        triage::preview(&m, &main, &rows, &keys.into_iter().collect()).await
    }
    .await;
    Ok(match r {
        Ok(v) => Reply::ok(v),
        Err(e) => as400(&e),
    })
}

pub(crate) async fn run_start(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    let items = triage_items(&b, true)?;
    let mailboxes: Option<Vec<String>> = match b.get("mailboxes") {
        None => None,
        Some(Value::Array(a)) if a.len() <= 20 => Some(
            a.iter()
                .map(|v| {
                    v.as_str()
                        .filter(|s| octipus_models::js::utf16_len(s) <= 400)
                        .map(str::to_owned)
                        .ok_or_else(invalid)
                })
                .collect::<Result<_, _>>()?,
        ),
        Some(_) => return Err(invalid()),
    };
    let newest = opt_int(&b, "newest", 1, 500)?;
    let run_scope = opt_literal(&b, "scope", &triage::SCOPES)?.map(str::to_owned);
    let m = mail!(state, p, raw, b);
    let scope = Scope::of(&p).ok_or_else(|| Failure::internal("no user"))?;
    let r: Result<Value, MErr> = async {
        let fallback =
            triage::fallback_mailbox(&m, &scope, param(raw.as_deref(), "provider").as_deref())
                .await?;
        let sources = triage::sources(
            &m,
            &scope,
            fallback.as_ref().map(|f| f.0.as_str()),
            items.as_deref(),
            mailboxes.as_deref(),
        )
        .await?;
        triage::start_run(&m, scope.clone(), sources, newest, run_scope)
    }
    .await;
    Ok(match r {
        Ok(run) => Reply::status(StatusCode::ACCEPTED, json!({ "run": run })),
        Err(e) => as400(&e),
    })
}

pub(crate) async fn run_get(State(state): St, Extension(p): Who, RawQuery(raw): RawQuery) -> Out {
    let m = mail!(state, p, raw, Obj::new());
    Ok(Reply::ok(json!({ "run": triage::current_run(&m.user) })))
}

pub(crate) async fn run_cancel(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let m = mail!(state, p, raw, loose_body(&bytes));
    Ok(Reply::ok(
        json!({ "cancelled": triage::cancel_run(&m.user), "run": triage::current_run(&m.user) }),
    ))
}

// ── routes/email-mailbox.ts ──────────────────────────────────────────────

macro_rules! or_mailbox {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return Ok(as_mailbox(&e)),
        }
    };
}

pub(crate) async fn messages(State(state): St, Extension(p): Who, RawQuery(raw): RawQuery) -> Out {
    let q = query(
        raw.as_deref(),
        &[
            ("folder", 20),
            ("q", 300),
            ("unread", 5),
            ("pageToken", 2100),
            ("limit", 3),
            ("provider", usize::MAX),
            ("account", 320),
            ("refresh", 5),
        ],
    )?;
    let provider = provider_query(&q)?;
    let m = mail!(state, p, raw, Obj::new());
    let folder = q.get("folder").cloned().unwrap_or_else(|| "inbox".into());
    if !FOLDERS.contains(&folder.as_str()) {
        return Ok(err(
            StatusCode::BAD_REQUEST,
            &format!("Unknown folder: {}", cut(&folder, 40)),
        ));
    }
    let Some(provider) = or_mailbox!(m.resolve_provider(provider.as_deref()).await) else {
        return Ok(Reply::ok(json!({ "provider": null, "items": [] })));
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let limit = q
        .get("limit")
        .and_then(|l| octipus_models::js::string_to_number(l))
        .filter(|n| *n != 0.0 && n.is_finite())
        .unwrap_or(25.0)
        .clamp(1.0, 50.0) as usize;
    let o = ListOptions {
        folder,
        q: q.get("q").filter(|s| !s.is_empty()).cloned(),
        unread: q.get("unread").is_some_and(|u| u == "true"),
        limit,
        page_token: q.get("pageToken").filter(|s| !s.is_empty()).cloned(),
        before: None,
    };
    let mut list = or_mailbox!(
        mailbox::list_messages(
            &m,
            provider,
            o,
            q.get("refresh").is_some_and(|r| r == "true")
        )
        .await
    );
    let items = list["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return Ok(Reply::ok(list));
    }
    list["items"] =
        triage::with_stored(&m, &m.key(provider), items, &m.account_of_request(provider))
            .await
            .into();
    Ok(Reply::ok(list))
}

pub(crate) async fn thread(
    State(state): St,
    Extension(p): Who,
    Path(thread): Path<String>,
    RawQuery(raw): RawQuery,
) -> Out {
    id_param(&thread, 1, 1024)?;
    let q = query(
        raw.as_deref(),
        &[("provider", usize::MAX), ("account", 320)],
    )?;
    let provider = provider_query(&q)?;
    let m = mail!(state, p, raw, Obj::new());
    let Some(provider) = or_mailbox!(m.resolve_provider(provider.as_deref()).await) else {
        return Ok(no_mailbox());
    };
    let account = m.account_of_request(provider);
    let messages: Vec<Value> = or_mailbox!(mailbox::get_thread(&m, provider, &thread).await)
        .into_iter()
        .map(|mut x| {
            if let Some(o) = x.as_object_mut() {
                o.extend(account.clone());
            }
            x
        })
        .collect();
    Ok(Reply::ok(json!({ "messages": messages })))
}

/// `downloadType`.
fn download_type(content_type: &str) -> String {
    static RISKY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(text/html|application/xhtml|image/svg|text/xml|application/xml|text/javascript|application/javascript)")
            .unwrap_or_else(|_| unreachable!())
    });
    static PLAIN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[\w.+-]+/[\w.+-]+$").unwrap_or_else(|_| unreachable!())
    });
    let lower = content_type.to_lowercase();
    let t = octipus_models::js::trim(lower.split(';').next().unwrap_or_default());
    if RISKY.is_match(t) || !PLAIN.is_match(t) {
        "application/octet-stream".into()
    } else {
        t.to_owned()
    }
}

pub(crate) async fn attachment(
    State(state): St,
    Extension(p): Who,
    Path((id, att)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Result<Response, Failure> {
    id_param(&id, 1, 1024)?;
    id_param(&att, 1, 1024)?;
    let q = query(
        raw.as_deref(),
        &[("provider", usize::MAX), ("account", 320)],
    )?;
    let provider = provider_query(&q)?;
    let m = match enter(&state, &p, raw.as_deref(), &Obj::new()).await? {
        Ok(m) => m,
        Err(r) => return Ok(r.into_response()),
    };
    let provider = match m.resolve_provider(provider.as_deref()).await {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(no_mailbox().into_response()),
        Err(e) => return Ok(as_mailbox(&e).into_response()),
    };
    let file = match mailbox::get_attachment(&m, provider, &id, &att).await {
        Ok(f) => f,
        Err(e) => return Ok(as_mailbox(&e).into_response()),
    };
    static BAD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\\/\x00-\x1f\x7f]+").unwrap_or_else(|_| unreachable!())
    });
    let cleaned = BAD.replace_all(&file.name, "_");
    let name = match cut(&cleaned, 200) {
        "" => "attachment",
        n => n,
    };
    let encoded = octipus_models::js::encode_uri_component(name);
    let mut res = Response::new(Body::from(file.content));
    let h = res.headers_mut();
    let put = |h: &mut HeaderMap, k: header::HeaderName, v: String| {
        if let Ok(v) = v.parse() {
            h.insert(k, v);
        }
    };
    put(h, header::CONTENT_TYPE, download_type(&file.content_type));
    put(
        h,
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{encoded}\"; filename*=UTF-8''{encoded}"),
    );
    put(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff".into());
    put(h, header::CACHE_CONTROL, "private, max-age=60".into());
    Ok(res)
}

pub(crate) async fn batch(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    let Some(Value::Array(ids)) = b.get("ids") else {
        return Err(invalid());
    };
    if ids.is_empty() || ids.len() > 100 {
        return Err(invalid());
    }
    let ids: Vec<String> = ids
        .iter()
        .map(|i| {
            i.as_str()
                .filter(|s| (1..=1024).contains(&octipus_models::js::utf16_len(s)))
                .map(str::to_owned)
                .ok_or_else(invalid)
        })
        .collect::<Result<_, _>>()?;
    let action = opt_literal(&b, "action", &BATCH_ACTIONS)?
        .ok_or_else(invalid)?
        .to_owned();
    let provider = opt_literal(&b, "provider", &["google", "microsoft"])?.map(str::to_owned);
    opt_str(&b, "account", 0, 320)?;
    let m = mail!(state, p, raw, b);
    let Some(provider) = or_mailbox!(m.resolve_provider(provider.as_deref()).await) else {
        return Ok(no_mailbox());
    };
    let (done, failed) = or_mailbox!(mailbox::batch_action(&m, provider, &ids, &action).await);
    match action.as_str() {
        "archive" => handled(
            &m.db,
            &m.user,
            provider,
            &done,
            "archived",
            "Archived in the inbox page",
            None,
        ),
        "trash" => handled(
            &m.db,
            &m.user,
            provider,
            &done,
            "other",
            "Moved to the trash in the inbox page",
            None,
        ),
        _ => {}
    }
    Ok(Reply::ok(json!({ "done": done, "failed": failed })))
}

// ── routes/email-compose.ts ──────────────────────────────────────────────

pub(crate) async fn upload(
    State(state): St,
    Extension(p): Who,
    headers: HeaderMap,
    body: Body,
) -> Out {
    let m = plain!(state, p);
    let too_large = || {
        err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "A file may be at most 25 MB.",
        )
    };
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(octipus_models::js::string_to_number)
        .unwrap_or(0.0);
    #[allow(clippy::cast_precision_loss)]
    if declared > send::UPLOAD_BODY_MAX as f64 {
        return Ok(too_large());
    }
    let Ok(collected) = http_body_util::Limited::new(body, send::UPLOAD_BODY_MAX)
        .collect()
        .await
    else {
        return Ok(too_large());
    };
    let bytes = collected.to_bytes();
    let Some(parts) = send::multipart(&headers, &bytes) else {
        return Ok(as_compose(&MErr::other("Could not read the form.")));
    };
    let Some((_, Some(name), ctype, content)) =
        parts.into_iter().rfind(|p| p.0 == "file" && p.1.is_some())
    else {
        return Ok(err(
            StatusCode::BAD_REQUEST,
            "Send the file as the form field \"file\".",
        ));
    };
    if content.len() > send::MAX_ATTACHMENT_BYTES {
        return Ok(too_large());
    }
    let name = if name.is_empty() {
        "attachment".to_owned()
    } else {
        name
    };
    Ok(match send::hold_upload(&m.user, &name, &ctype, content) {
        Ok(v) => Reply::ok(v),
        Err(e) => as_compose(&e),
    })
}

pub(crate) async fn drop_upload(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
) -> Out {
    id_param(&id, 1, 64)?;
    let m = plain!(state, p);
    send::drop_uploads(&m.user, &[id]);
    Ok(Reply::ok(json!({ "removed": true })))
}

macro_rules! or_compose {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return Ok(as_compose(&e)),
        }
    };
}

pub(crate) async fn snooze(
    State(state): St,
    Extension(p): Who,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Out {
    let b = body_obj(&bytes)?;
    let Some(Value::Array(ids)) = b.get("ids") else {
        return Err(invalid());
    };
    if ids.is_empty() || ids.len() > 100 {
        return Err(invalid());
    }
    let ids: Vec<String> = ids
        .iter()
        .map(|i| {
            i.as_str()
                .filter(|s| (1..=1024).contains(&octipus_models::js::utf16_len(s)))
                .map(str::to_owned)
                .ok_or_else(invalid)
        })
        .collect::<Result<_, _>>()?;
    let wake_at = req_str(&b, "wakeAt", 1, 40)?.to_owned();
    let provider = opt_literal(&b, "provider", &["google", "microsoft"])?.map(str::to_owned);
    opt_str(&b, "account", 0, 320)?;
    let thread_id = opt_str(&b, "threadId", 0, 1024)?.map(str::to_owned);
    let from = address_schema(b.get("from"))?;
    let subject = req_str(&b, "subject", 0, 2000)?.to_owned();
    let snippet = req_str(&b, "snippet", 0, 2000)?.to_owned();
    let m = mail!(state, p, raw, b);
    let Some(provider) = or_compose!(m.resolve_provider(provider.as_deref()).await) else {
        return Ok(no_mailbox());
    };
    let (view, done, warning) = or_compose!(
        snooze::snooze(
            &m,
            provider,
            snooze::Request {
                ids,
                wake_at: &wake_at,
                thread_id: thread_id.as_deref(),
                from_email: from["email"].as_str().unwrap_or_default(),
                from_name: from["name"].as_str(),
                subject: &subject,
                snippet: &snippet,
            }
        )
        .await
    );
    handled(
        &m.db,
        &m.user,
        provider,
        &done,
        "other",
        "Snoozed in the inbox page",
        None,
    );
    let mut out = json!({ "snoozed": view });
    if let Some(w) = warning {
        out["warning"] = w.into();
    }
    Ok(Reply::ok(out))
}

pub(crate) async fn snoozed(State(state): St, Extension(p): Who, RawQuery(raw): RawQuery) -> Out {
    let q = query(
        raw.as_deref(),
        &[("provider", usize::MAX), ("account", 320)],
    )?;
    let provider = provider_query(&q)?;
    let m = mail!(state, p, raw, Obj::new());
    let provider = match provider {
        Some(p) => or_compose!(m.resolve_provider(Some(&p)).await),
        None => None,
    };
    Ok(Reply::ok(
        json!({ "snoozed": or_compose!(snooze::list(&m, provider).await) }),
    ))
}

pub(crate) async fn unsnooze(State(state): St, Extension(p): Who, Path(id): Path<String>) -> Out {
    if !imap::is_uuid(&id) {
        return Err(invalid());
    }
    let m = plain!(state, p);
    if !or_compose!(snooze::unsnooze(&m, &id).await) {
        return Ok(err(StatusCode::NOT_FOUND, "Not snoozed"));
    }
    Ok(Reply::ok(json!({ "unsnoozed": true })))
}

pub(crate) async fn dismiss(State(state): St, Extension(p): Who, Path(id): Path<String>) -> Out {
    if !imap::is_uuid(&id) {
        return Err(invalid());
    }
    let m = plain!(state, p);
    if !or_compose!(snooze::dismiss(&m, &id).await) {
        return Ok(err(StatusCode::NOT_FOUND, "Not snoozed"));
    }
    Ok(Reply::ok(json!({ "dismissed": true })))
}

// ── routes/email-imap.ts ─────────────────────────────────────────────────

/// `readable`: the IMAP message the caller reaches and the models may read, or the refusal.
async fn readable(
    state: &Arc<AppState>,
    p: &Principal,
    id: &str,
) -> Result<Result<(Mail, Value), Reply>, Failure> {
    let (Some(u), Some(scope)) = (p.user.as_ref(), Scope::of(p)) else {
        return Ok(Err(unauthenticated()));
    };
    let m = Mail::of(state, &u.id).await?;
    let Some((msg, level)) = imap::read(&m.db, &scope, id).await? else {
        return Ok(Err(err(StatusCode::NOT_FOUND, "Message not found")));
    };
    match imap::ai_refusal(state, &u.id, level, "everyday").await {
        Ok(None) => Ok(Ok((m.carrying(Content::of_level(level)), msg))),
        Ok(Some(r)) => Ok(Err(err(StatusCode::FORBIDDEN, &r))),
        Err(e) => Err(Failure::internal(e.msg())),
    }
}

macro_rules! readable {
    ($state:expr, $p:expr, $id:expr) => {
        match readable(&$state, &$p, &$id).await? {
            Ok(x) => x,
            Err(r) => return Ok(r),
        }
    };
}

pub(crate) async fn imap_summarize(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
) -> Out {
    id_param(&id, 1, 64)?;
    let (m, msg) = readable!(state, p, id);
    Ok(Reply::ok(
        json!({ "summary": or400!(triage::summarize(&m, &msg).await) }),
    ))
}

pub(crate) async fn imap_reply_options(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
) -> Out {
    id_param(&id, 1, 64)?;
    let (m, msg) = readable!(state, p, id);
    Ok(Reply::ok(
        json!({ "options": or400!(triage::reply_options(&m, &msg).await) }),
    ))
}

pub(crate) async fn imap_draft(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Out {
    id_param(&id, 1, 64)?;
    let b = body_obj(&bytes)?;
    let instruction = opt_str(&b, "instruction", 0, 500)?.map(str::to_owned);
    let (m, msg) = readable!(state, p, id);
    Ok(Reply::ok(or400!(
        triage::draft(&m, &msg, instruction.as_deref()).await
    )))
}

pub(crate) async fn imap_task(State(state): St, Extension(p): Who, Path(id): Path<String>) -> Out {
    id_param(&id, 1, 64)?;
    let Some(scope) = Scope::of(&p) else {
        return Ok(unauthenticated());
    };
    let db = &super::native(&state)?.db;
    let Some((msg, _)) = imap::read(db, &scope, &id).await? else {
        return Ok(err(StatusCode::NOT_FOUND, "Message not found"));
    };
    let t = or400!(email_task(db, &p, &msg).await);
    Ok(Reply::ok(json!({ "task": t })))
}

pub(crate) async fn imap_label(
    State(state): St,
    Extension(p): Who,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Out {
    id_param(&id, 1, 64)?;
    let b = body_obj(&bytes)?;
    let priority = opt_literal(&b, "priority", &PRIORITIES)?
        .ok_or_else(invalid)?
        .to_owned();
    let category = req_str(&b, "category", 1, 100)?.to_owned();
    let (Some(u), Some(scope)) = (p.user.as_ref(), Scope::of(&p)) else {
        return Ok(unauthenticated());
    };
    let db = &super::native(&state)?.db;
    if !triage::categories(db, &u.id).await?.contains_key(&category) {
        return Ok(err(
            StatusCode::BAD_REQUEST,
            &format!("Unknown category: {category}"),
        ));
    }
    let read = imap::read(db, &scope, &id).await?;
    let Some((msg, _)) = read.filter(|(m, _)| m["status"] == "received") else {
        return Ok(err(StatusCode::NOT_FOUND, "Message not found"));
    };
    let key = msg["mailbox"].as_str().unwrap_or_default().to_owned();
    triage::upsert_user_label(db, &u.id, &key, &msg, &priority, &category).await?;
    Ok(Reply::ok(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    #[test]
    fn titles_and_download_types() {
        assert_eq!(super::task_title("  a \n b "), "a b");
        assert_eq!(super::task_title(&"x".repeat(250)).chars().count(), 200);
        assert_eq!(
            super::download_type("Text/HTML; x"),
            "application/octet-stream"
        );
        assert_eq!(super::download_type("application/pdf"), "application/pdf");
    }
}
