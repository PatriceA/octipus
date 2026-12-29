//! Guest links (docs/GUEST-LINKS.md): a read-only link to one chat session
//! for someone without an account, for 24 hours. A guest reads the title and
//! the text of the user's and the assistant's messages, and may leave a
//! message that waits until the owner sends or dismisses it.
//!
//! The owner's routes are under `/api/sessions/{id}/`, the guest's are
//! `/api/guest/session` and `/api/guest/messages`. The link is the guest's only
//! credential: a random 256-bit token, of which only the SHA-256 is kept. It
//! travels in the page address after `#` (never sent to a server) and from
//! there to the API in the [`TOKEN_HEADER`] header, so no access log has it.
//!
//! What a guest sees is an allow-list ([`transcript`]), and whether a session
//! may be shown at all ([`unshareable`]) is asked again on every read.

use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_agent::service::{MessageOptions, TurnOptions};
use octipus_security::crypto::{base64url, random_bytes, sha256_hex};
use regex::Regex;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::agents::host;
use super::channels::media::senders_words;
use super::sessions::{body_object, find_scoped, has_chat_scope, may_act, user_of, uuid_param};
use super::spaces::{Out, Refusal, done, iso};
use crate::AppState;
use crate::companion_supervisor::reports::external_chats_allowed;
use crate::pipeline::{Failure, Principal, Reply, check};

/// The request header a guest page sends the link's token in.
pub(crate) const TOKEN_HEADER: &str = "x-octipus-guest";
const PAGE: &str = "/guest#";
const LIFETIME_HOURS: i32 = 24;
/// Links of one session that work at the same time.
const MAX_LINKS: i64 = 10;
/// Guest messages of one session that wait for the owner at the same time.
const MAX_WAITING: i64 = 10;
/// Characters of one guest message.
const MAX_MESSAGE_CHARS: usize = 4_000;
/// Bytes of the request that leaves one: the longest message fits, also when a
/// client escapes every character as `\uXXXX` pairs.
pub(crate) const MAX_BODY: usize = 64 * 1024;
/// The newest messages a guest is shown, their total size and one's size.
const MAX_SHOWN: i64 = 200;
const MAX_SHOWN_BYTES: usize = 500_000;
const MAX_SHOWN_CHARS: usize = 40_000;
/// What a sent guest message starts with, for the model and for everyone who
/// reads the conversation afterwards.
const FROM_GUEST: &str =
    "Message from a guest (someone with a link to this conversation, not the account owner):\n\n";

/// What the owner is told before and after making a link.
const NOTICE: &str = "Anyone who has the link can read this conversation's title and the text of your and the \
    assistant's messages, without signing in, including messages written after you make the link. The assistant's \
    answers can quote files, mail and other things it read for you. They do not see tool calls, attached files or \
    your other conversations. They can leave messages; none reaches the assistant unless you send it. The link \
    works for 24 hours, or until you turn it off.";

/// How the web app and quick ask word a message made of files only.
const FILES_ONLY: &str = "Attached: ";
const DEAD_LINK: &str = "This link does not work. It may have expired or been turned off.";

/// What of a session decides whether it may be shared.
#[derive(sqlx::FromRow)]
struct Shared {
    own_chat: bool,
    personal: bool,
    active: bool,
    level: Option<i64>,
    label: Option<String>,
}

/// Why the content of `session` may not be shown to someone without an
/// account; `None` when it may. `owner` must be the session's owner.
async fn unshareable(
    db: &PgPool,
    session: &str,
    owner: &str,
) -> Result<Option<(StatusCode, &'static str)>, Failure> {
    if crate::policy::current().guest_links_off {
        return Ok(Some((
            StatusCode::FORBIDDEN,
            "Guest links are turned off by the policy file of this Octipus.",
        )));
    }
    let row: Option<Shared> = sqlx::query_as(
        "SELECT s.kind = 'chat' AND s.group_channel_id IS NULL
                  AND NOT coalesce(s.context ? 'remoteRoom', false)
                  AND NOT EXISTS (SELECT 1 FROM companion_settings c WHERE c.supervisor_session_id = s.id)
                  AS own_chat,
                coalesce((SELECT w.kind = 'personal' FROM workspaces w WHERE w.id = s.workspace_id), true)
                  AS personal,
                u.is_active AND u.kind = 'local' AS active,
                s.protection_level::int8 AS level, s.flow_label::text AS label
           FROM sessions s JOIN users u ON u.id = s.user_id
          WHERE s.id = $1::uuid AND s.user_id = $2::uuid",
    )
    .bind(session)
    .bind(owner)
    .fetch_optional(db)
    .await?;
    let Some(Shared {
        own_chat,
        personal,
        active,
        level,
        label,
    }) = row
    else {
        return Ok(Some((StatusCode::NOT_FOUND, "Session not found")));
    };
    if !own_chat || !active {
        return Ok(Some((
            StatusCode::CONFLICT,
            "Only your own chats can be shared with a guest link.",
        )));
    }
    if !personal {
        return Ok(Some((
            StatusCode::CONFLICT,
            "Chats in a shared space cannot be shared with a guest link: it would show the space's content to \
             people who are not in the space.",
        )));
    }
    // The rule for a conversation's words leaving Octipus: the stored level,
    // or the higher one the running process raised it to, and no secrets.
    let level = level.max(octipus_tools::session_level::raised_level(session));
    let label = match label {
        Some(text) => serde_json::from_str(&text)
            .map_err(|e| Failure::internal(format!("flow label: {e}")))?,
        None => Value::Null,
    };
    if !external_chats_allowed(level, &label) {
        return Ok(Some((
            StatusCode::CONFLICT,
            "This conversation is protected (level 3 or higher, or it holds secrets), so it cannot be shared.",
        )));
    }
    Ok(None)
}

// ---------------------------------------------------------------- the owner

fn refused(status: StatusCode, error: &str) -> Refusal {
    Refusal::Reply(Reply::status(status, json!({ "error": error })))
}

/// The caller's id, when `id` names a chat of theirs: an admin who can read
/// another user's chat by id is told there is none.
async fn own_session<'a>(db: &PgPool, p: &'a Principal, id: &str) -> Out<&'a str> {
    let user = user_of(p)?;
    if !has_chat_scope(p) {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "API token missing required scope \"api:chat\"",
        ));
    }
    let session = find_scoped(db, p, id).await?;
    if !may_act(session.as_ref(), &user.id) {
        return Err(refused(StatusCode::NOT_FOUND, "Session not found"));
    }
    Ok(&user.id)
}

/// Making a link and sending a guest's words both open the owner's account to
/// someone else: only the owner in person does them, not an API token, an
/// agent or an admin acting as them.
fn in_person(p: &Principal) -> Out<()> {
    if p.is_in_person_write() {
        Ok(())
    } else {
        Err(refused(
            StatusCode::FORBIDDEN,
            "Sign in to the app as yourself to do this",
        ))
    }
}

/// `GET /api/sessions/{id}/guest-links`: the links that work, what a link
/// shows, and why none can be made when none can.
pub(crate) async fn links(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let db = state.db()?;
            let user = own_session(db, &p, &id).await?;
            let why = unshareable(db, &id, user).await?.map(|(_, why)| why);
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT json_build_object('id', id, 'createdAt', {}, 'expiresAt', {}, 'lastReadAt', {})::text
                   FROM session_guest_links
                  WHERE session_id = $1::uuid AND revoked_at IS NULL AND expires_at > now()
                  ORDER BY created_at DESC",
                iso("created_at"),
                iso("expires_at"),
                iso("last_read_at"),
            )))
            .bind(&id)
            .fetch_all(db)
            .await?;
            let links = parsed(&rows)?;
            Ok(Reply::ok(
                json!({ "links": links, "notice": NOTICE, "unavailable": why }),
            ))
        }
        .await,
    )
}

fn parsed(rows: &[String]) -> Result<Vec<Value>, Failure> {
    rows.iter()
        .map(|r| serde_json::from_str(r).map_err(|e| Failure::internal(e.to_string())))
        .collect()
}

/// `POST /api/sessions/{id}/guest-links`: a new link. The answer is the only
/// place the link is ever written out.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let db = state.db()?;
            let user = own_session(db, &p, &id).await?;
            in_person(&p)?;
            if let Some((status, why)) = unshareable(db, &id, user).await? {
                return Err(refused(status, why));
            }
            let token =
                base64url(&random_bytes::<32>().map_err(|e| Failure::internal(e.to_string()))?);
            let mut tx = db.begin().await?;
            lock(&mut tx, &id).await?;
            let active: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM session_guest_links
                  WHERE session_id = $1::uuid AND revoked_at IS NULL AND expires_at > now()",
            )
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
            if active >= MAX_LINKS {
                return Err(refused(
                    StatusCode::CONFLICT,
                    "This conversation already has 10 links that work. Turn one off first.",
                ));
            }
            let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
                "INSERT INTO session_guest_links (session_id, user_id, token_hash, expires_at)
                 VALUES ($1::uuid, $2::uuid, $3, now() + make_interval(hours => $4))
                 RETURNING json_build_object('id', id, 'expiresAt', {})::text",
                iso("expires_at")
            )))
            .bind(&id)
            .bind(user)
            .bind(sha256_hex(token.as_bytes()))
            .bind(LIFETIME_HOURS)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            let mut link: Value =
                serde_json::from_str(&row).map_err(|e| Failure::internal(e.to_string()))?;
            let path = format!("{PAGE}{token}");
            // The install's public address when it has one; else the app
            // builds the link from the address it was opened at.
            let url = super::calendar_feed::public_url(&state)
                .await
                .map(|base| format!("{}{path}", base.trim_end_matches('/')));
            link["path"] = json!(path);
            link["url"] = json!(url);
            link["notice"] = json!(NOTICE);
            Ok(Reply::ok(link))
        }
        .await,
    )
}

/// One writer at a time per session, so that the caps hold.
async fn lock(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('guest-links:' || $1, 0))")
        .bind(session)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// `DELETE /api/sessions/{id}/guest-links/{linkId}`: the link stops working at
/// once. What its guest already left still waits for the owner.
pub(crate) async fn revoke(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, link)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    uuid_param(&link)?;
    done(
        async {
            let db = state.db()?;
            own_session(db, &p, &id).await?;
            let gone = sqlx::query(
                "UPDATE session_guest_links SET revoked_at = now()
                  WHERE id = $1::uuid AND session_id = $2::uuid AND revoked_at IS NULL",
            )
            .bind(&link)
            .bind(&id)
            .execute(db)
            .await?;
            if gone.rows_affected() == 0 {
                return Err(refused(StatusCode::NOT_FOUND, "Link not found"));
            }
            Ok(Reply::ok(json!({ "success": true })))
        }
        .await,
    )
}

/// `GET /api/sessions/{id}/guest-messages`: what waits for the owner, and
/// whether a link works, so that more may come.
pub(crate) async fn waiting(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let db = state.db()?;
            own_session(db, &p, &id).await?;
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT json_build_object('id', id, 'content', content, 'createdAt', {})::text
                   FROM session_guest_messages WHERE session_id = $1::uuid ORDER BY created_at, id",
                iso("created_at")
            )))
            .bind(&id)
            .fetch_all(db)
            .await?;
            let linked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM session_guest_links
                   WHERE session_id = $1::uuid AND revoked_at IS NULL AND expires_at > now())",
            )
            .bind(&id)
            .fetch_one(db)
            .await?;
            Ok(Reply::ok(
                json!({ "messages": parsed(&rows)?, "linked": linked }),
            ))
        }
        .await,
    )
}

/// `POST /api/sessions/{id}/guest-messages/{messageId}/send`: the owner sends
/// a waiting message. It runs as a turn of theirs, marked as a guest's, after
/// whatever runs now; the answer arrives as every turn's does.
pub(crate) async fn send(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, message)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    uuid_param(&message)?;
    done(
        async {
            let db = state.db()?.clone();
            let user = own_session(&db, &p, &id).await?.to_owned();
            in_person(&p)?;
            let service = Arc::clone(&host(&state)?.service);
            // Taken before it is sent, so that it is sent once.
            let taken: Option<(String, String, String)> = sqlx::query_as(
                "DELETE FROM session_guest_messages WHERE id = $1::uuid AND session_id = $2::uuid
                 RETURNING link_id::text, content, created_at::text",
            )
            .bind(&message)
            .bind(&id)
            .fetch_optional(&db)
            .await?;
            let Some((link, content, created)) = taken else {
                return Err(refused(StatusCode::NOT_FOUND, "Message not found"));
            };
            let turn = base64url(
                &random_bytes::<16>().map_err(|e| Failure::internal(e.to_string()))?,
            );
            // Its place in the session's queue, before the answer: a stop
            // from then on finds it there.
            let place = service.turns.reserve(
                &id,
                TurnOptions {
                    owner: Some(user.clone()),
                    ..TurnOptions::default()
                },
            );
            let opts = MessageOptions {
                reservation: Some(place),
                channel: Some("webchat".into()),
                turn_id: Some(turn.clone()),
                workspace_id: p.workspace_id().map(str::to_owned),
                ..MessageOptions::default()
            };
            let session = id.clone();
            tokio::spawn(async move {
                let sent = format!("{FROM_GUEST}{content}");
                let started: Result<String, sqlx::Error> =
                    sqlx::query_scalar("SELECT clock_timestamp()::text")
                        .fetch_one(&db)
                        .await;
                let ended = Box::pin(service.handle_message(&session, &user, &sent, opts)).await;
                // A turn dropped before it stored the message (stopped while
                // it waited, or refused) gives it back to the waiting list.
                let stored: Result<bool, sqlx::Error> = match started {
                    Ok(started) => {
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM messages WHERE session_id = $1::uuid AND role = 'user'
                               AND content = $2 AND created_at >= $3::timestamptz - interval '1 minute')",
                        )
                        .bind(&session)
                        .bind(&sent)
                        .bind(started)
                        .fetch_one(&db)
                        .await
                    }
                    Err(err) => Err(err),
                };
                match stored {
                    Ok(true) => {}
                    Ok(false) => {
                        let back = sqlx::query(
                            "INSERT INTO session_guest_messages (link_id, session_id, content, created_at)
                             VALUES ($1::uuid, $2::uuid, $3, $4::timestamptz)",
                        )
                        .bind(&link)
                        .bind(&session)
                        .bind(&content)
                        .bind(&created)
                        .execute(&db)
                        .await;
                        if let Err(err) = back {
                            tracing::error!(%err, session_id = session, "A guest message was neither sent nor kept");
                        }
                    }
                    Err(err) => {
                        tracing::error!(%err, session_id = session, "Could not tell whether a guest message was sent");
                    }
                }
                service
                    .publish_turn_end(&user, &session, Some(&turn), false, &ended)
                    .await;
            });
            Ok(Reply::status(StatusCode::ACCEPTED, json!({ "success": true })))
        }
        .await,
    )
}

/// `DELETE /api/sessions/{id}/guest-messages/{messageId}`: the owner throws a
/// waiting message away.
pub(crate) async fn dismiss(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, message)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    uuid_param(&message)?;
    done(
        async {
            let db = state.db()?;
            own_session(db, &p, &id).await?;
            in_person(&p)?;
            let gone = sqlx::query(
                "DELETE FROM session_guest_messages WHERE id = $1::uuid AND session_id = $2::uuid",
            )
            .bind(&message)
            .bind(&id)
            .execute(db)
            .await?;
            if gone.rows_affected() == 0 {
                return Err(refused(StatusCode::NOT_FOUND, "Message not found"));
            }
            Ok(Reply::ok(json!({ "success": true })))
        }
        .await,
    )
}

// ---------------------------------------------------------------- the guest

/// A link that works now.
struct Link {
    id: String,
    session: String,
    expires_at: String,
}

/// The link whose token the request carries. Unknown, expired, turned off and
/// no longer shareable are all `None`: a guest is told none of it apart.
async fn link_of(db: &PgPool, headers: &HeaderMap) -> Result<Option<Link>, Failure> {
    // Every token is 32 bytes in base64url.
    let Some(token) = headers
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|t| t.len() == 43)
    else {
        return Ok(None);
    };
    let row: Option<(String, String, String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT id::text, session_id::text, user_id::text, {} FROM session_guest_links
          WHERE token_hash = $1 AND revoked_at IS NULL AND expires_at > now()",
        iso("expires_at")
    )))
    .bind(sha256_hex(token.as_bytes()))
    .fetch_optional(db)
    .await?;
    let Some((id, session, owner, expires_at)) = row else {
        return Ok(None);
    };
    if unshareable(db, &session, &owner).await?.is_some() {
        return Ok(None);
    }
    Ok(Some(Link {
        id,
        session,
        expires_at,
    }))
}

/// A guest's answer is never stored, indexed or passed on as a referrer.
fn private(status: StatusCode, body: &Value) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.insert(
        "x-robots-tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    response
}

fn dead_link() -> Response {
    private(StatusCode::NOT_FOUND, &json!({ "error": DEAD_LINK }))
}

/// `GET /api/guest/session`: the title, the messages and what this link's
/// guest left that still waits.
pub(crate) async fn guest_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let db = state.db()?;
    let Some(link) = link_of(db, &headers).await? else {
        return Ok(dead_link());
    };
    let title: Option<String> =
        sqlx::query_scalar("SELECT title FROM sessions WHERE id = $1::uuid")
            .bind(&link.session)
            .fetch_one(db)
            .await?;
    let title = title.as_deref().map(shown_title).transpose()?.flatten();
    let (messages, truncated) = transcript(db, &link.session).await?;
    let waiting: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('text', content, 'at', {})::text
           FROM session_guest_messages WHERE link_id = $1::uuid ORDER BY created_at, id",
        iso("created_at")
    )))
    .bind(&link.id)
    .fetch_all(db)
    .await?;
    sqlx::query(
        "UPDATE session_guest_links SET last_read_at = now()
          WHERE id = $1::uuid AND (last_read_at IS NULL OR last_read_at < now() - interval '1 minute')",
    )
    .bind(&link.id)
    .execute(db)
    .await?;
    Ok(private(
        StatusCode::OK,
        &json!({
            "title": title,
            "expiresAt": link.expires_at,
            "messages": messages,
            "truncated": truncated,
            "waiting": parsed(&waiting)?,
        }),
    ))
}

/// `POST /api/guest/messages` `{content}`: a message that waits for the owner.
pub(crate) async fn guest_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Failure> {
    let db = state.db()?;
    let Some(link) = link_of(db, &headers).await? else {
        return Ok(dead_link());
    };
    let (allowed, _, retry) = check(db, &format!("guest:post:{}", link.id), 5.0, 60).await?;
    if !allowed {
        return Ok(private(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "error": "Too many messages. Please wait a moment.", "retryAfter": retry }),
        ));
    }
    let content = body_object(&body)?
        .get("content")
        .and_then(Value::as_str)
        .map(reviewable)
        .transpose()?
        .unwrap_or_default();
    if content.is_empty() || content.chars().count() > MAX_MESSAGE_CHARS {
        return Ok(private(
            StatusCode::BAD_REQUEST,
            &json!({ "error": format!("A message holds 1 to {MAX_MESSAGE_CHARS} characters.") }),
        ));
    }
    let mut tx = db.begin().await?;
    lock(&mut tx, &link.session).await?;
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM session_guest_messages WHERE session_id = $1::uuid",
    )
    .bind(&link.session)
    .fetch_one(&mut *tx)
    .await?;
    if waiting >= MAX_WAITING {
        return Ok(private(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "error": "Too many messages are waiting. Please wait until the owner has read them." }),
        ));
    }
    sqlx::query(
        "INSERT INTO session_guest_messages (link_id, session_id, content) VALUES ($1::uuid, $2::uuid, $3)",
    )
    .bind(&link.id)
    .bind(&link.session)
    .bind(&content)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    // One notification per batch, not one per message.
    if waiting == 0 {
        let told = sqlx::query(
            "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
             SELECT user_id, workspace_id, 'guest_message', 'A guest left a message',
                    'In \"' || coalesce(title, 'Untitled conversation') || '\". Open it to send or dismiss the message.',
                    jsonb_build_object('sessionId', id)
               FROM sessions WHERE id = $1::uuid",
        )
        .bind(&link.session)
        .execute(db)
        .await;
        if let Err(err) = told {
            tracing::error!(%err, session_id = link.session, "Could not notify the owner of a guest message");
        }
    }
    Ok(private(StatusCode::OK, &json!({ "success": true })))
}

/// What a guest sees of a session, oldest first, and whether older messages
/// were left out. An allow-list: the user's own messages and the answers of an
/// agent or a model. Tool rows, system rows, hidden rows, commands and their
/// replies, monitor notices, companion reports and refusals are not in it.
async fn transcript(db: &PgPool, session: &str) -> Result<(Vec<Value>, bool), Failure> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT m.role::text, left(m.content, 200000), coalesce(m.metadata, '{{}}'::jsonb)::text, {}
           FROM messages m
          WHERE m.session_id = $1::uuid
            AND coalesce(m.metadata->>'visibility', 'visible') <> 'internal'
            AND NOT coalesce(m.metadata, '{{}}'::jsonb) ?| array['monitorNotice', 'companionReport', 'limit']
            AND ((m.role = 'user' AND coalesce(m.metadata->>'trigger', 'user') = 'user'
                    AND m.content !~ '^\\s*/[A-Za-z][A-Za-z0-9_-]*(\\s|$)')
              OR (m.role = 'assistant'
                    AND (m.agent_id IS NOT NULL OR m.metadata->>'directReply' = 'true')))
          ORDER BY m.created_at DESC, m.id DESC LIMIT $2",
        iso("m.created_at")
    )))
    .bind(session)
    .bind(MAX_SHOWN + 1)
    .fetch_all(db)
    .await?;
    let mut truncated = i64::try_from(rows.len()).unwrap_or(i64::MAX) > MAX_SHOWN;
    let mut size = 0;
    let mut shown = Vec::new();
    for (role, content, metadata, at) in rows
        .into_iter()
        .take(usize::try_from(MAX_SHOWN).unwrap_or(usize::MAX))
    {
        let metadata: Value = serde_json::from_str(&metadata)
            .map_err(|e| Failure::internal(format!("message metadata: {e}")))?;
        let Some((from, text)) = shown_text(&role, &content, &metadata)? else {
            continue;
        };
        size += text.len();
        if size > MAX_SHOWN_BYTES {
            truncated = true;
            break;
        }
        shown.push(json!({ "from": from, "text": text, "at": at }));
    }
    shown.reverse();
    Ok((shown, truncated))
}

struct Patterns {
    /// Files named in the text by an older client (`Attached file: <path>`).
    attached_line: Regex,
    thinking: Regex,
    /// Addresses that are themselves the key to a file, form, space or
    /// account, up to the key: an invite is `/join/<token>`, also inside a
    /// sign-in address's `returnTo`.
    secret_address: Regex,
    /// A share link's token in a query, whatever the address before it.
    share_token: Regex,
    /// Characters that show as nothing or reorder what is around them: zero
    /// width, direction controls, variation selectors, Unicode tags.
    unseen: Regex,
}

static PATTERNS: LazyLock<Result<Patterns, regex::Error>> = LazyLock::new(|| {
    Ok(Patterns {
        attached_line: Regex::new(r"(?m)^Attached file: [^\n]*\.octipus/attachments/[^\n]*$")?,
        thinking: Regex::new(r"(?is)<think(?:ing)?>.*?</think(?:ing)?>")?,
        secret_address: Regex::new(
            r"(/api/media/public/|/api/feeds/calendar/|/invites/|/join/|%2[Ff]join%2[Ff]|/forms/|/guest#)[A-Za-z0-9._~%+=-]{16,}",
        )?,
        share_token: Regex::new(r"([?&](?:t|vt)=)[A-Za-z0-9._~%+=-]{16,}")?,
        unseen: Regex::new(r"[\p{Default_Ignorable_Code_Point}\x{FFF9}-\x{FFFB}]")?,
    })
});

fn patterns() -> Result<&'static Patterns, Failure> {
    PATTERNS
        .as_ref()
        .map_err(|e| Failure::internal(format!("guest patterns: {e}")))
}

/// A guest's words as the owner can review them: a model reads nothing that
/// the owner does not see. Lines and tabs stay.
fn reviewable(text: &str) -> Result<String, Failure> {
    let text: String = text
        .replace("\r\n", "\n")
        .replace(['\r', '\u{2028}', '\u{2029}'], "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    Ok(patterns()?.unseen.replace_all(&text, "").trim().to_owned())
}

/// Whether `/a/<name>` followed by `rest` is an artifact's address. A name
/// holds no dot and no capital and only `/embed`, `/export/…` and `/data/…`
/// lie under it, so `src/a/lib.rs` is a file.
fn opens_artifact(rest: &str) -> bool {
    let mut after = rest.chars();
    match after.next() {
        None | Some('?' | '#') => true,
        Some('/') => {
            // What is not plain ASCII ends the part: "/…" after a sentence.
            let part = after.as_str();
            let end = part.find(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c)));
            let part = &part[..end.unwrap_or(part.len())];
            ["", "embed", "export", "data"]
                .contains(&part.trim_end_matches(|c: char| c.is_ascii_punctuation()))
        }
        // The name goes on: `myFile`, `lib.rs`, `a_b`.
        Some(c) if c.is_ascii_alphanumeric() => false,
        Some('.' | '_' | '%' | '~' | '+' | '=') => {
            !after.next().is_some_and(|c| c.is_ascii_alphanumeric())
        }
        Some(_) => true,
    }
}

/// `text` with the name in every artifact address replaced. Each `/a/` is
/// looked at by itself, also one inside another, as whatever stands before it
/// may be a host with or without a scheme, a label or an earlier address.
fn without_artifact_names(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (at, _) in text.match_indices('/') {
        let Some(after) = text[at..].strip_prefix("/a/") else {
            continue;
        };
        let rest = after
            .trim_start_matches(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        let name = after.len() - rest.len();
        if name == 0 || after.starts_with('-') || !opens_artifact(rest) {
            continue;
        }
        let start = at + "/a/".len();
        out.push_str(&text[copied..start]);
        out.push_str("[removed]");
        copied = start + name;
    }
    out.push_str(&text[copied..]);
    out
}

/// `text` without the addresses a guest could open something with.
fn redacted(text: &str) -> Result<String, Failure> {
    let p = patterns()?;
    let text = p.secret_address.replace_all(text, "${1}[removed]");
    let text = without_artifact_names(&text);
    Ok(p.share_token
        .replace_all(&text, "${1}[removed]")
        .into_owned())
}

/// A title may stop inside `/embed`, `/export/` or `/data/` after an artifact's
/// name, which would then not be seen as one. The cut-off part goes.
fn without_cut_route(title: &str) -> &str {
    match title.rfind('/') {
        Some(at)
            if at + 1 < title.len()
                && ["embed", "export", "data"]
                    .iter()
                    .any(|route| route.starts_with(&title[at + 1..])) =>
        {
            &title[..=at]
        }
        _ => title,
    }
}

/// The chat's title as a guest reads it. It may be the start of the first
/// message, so what Octipus added to that one is taken out here too.
fn shown_title(title: &str) -> Result<Option<String>, Failure> {
    // Made from a message of files only, it lists their names, cut off or not.
    if title.starts_with(FILES_ONLY) {
        return Ok(None);
    }
    let title = senders_words(title);
    // A file an older client named in the message: the line breaks are gone.
    let title = title
        .split_once("Attached file: ")
        .map_or(title.as_str(), |(before, _)| before);
    let title = redacted(without_cut_route(title))?;
    let title = title.trim();
    Ok((!title.is_empty()).then(|| title.to_owned()))
}

/// One message as a guest reads it: who wrote it and its text, without what
/// Octipus added to it. `None`: nothing of it is shown.
fn shown_text(
    role: &str,
    content: &str,
    metadata: &Value,
) -> Result<Option<(&'static str, String)>, Failure> {
    let p = patterns()?;
    let (from, text) = if role == "assistant" {
        // The sources footer Octipus appends names files and addresses.
        let text = match content.rfind("\n\n_Sources: ") {
            Some(at) if content.ends_with('_') => &content[..at],
            _ => content,
        };
        let text = p.thinking.replace_all(text, "");
        (
            "assistant",
            super::voice::speech_text::without_inline_ui(&text),
        )
    } else {
        // A message of files only says their names, as the client knew them:
        // not always as the stored files are called.
        let files = metadata["attachments"]
            .as_array()
            .is_some_and(|a| !a.is_empty());
        if files && content.starts_with(FILES_ONLY) && !content.contains('\n') {
            return Ok(None);
        }
        let text = p.attached_line.replace_all(content, "");
        let text = senders_words(&text);
        match text.strip_prefix(FROM_GUEST) {
            Some(rest) => ("guest", rest.to_owned()),
            None => ("owner", text),
        }
    };
    let text = redacted(&text)?;
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some((from, text.chars().take(MAX_SHOWN_CHARS).collect())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(role: &str, content: &str, metadata: &Value) -> Option<(&'static str, String)> {
        shown_text(role, content, metadata).unwrap_or(None)
    }

    #[test]
    fn what_octipus_added_to_a_message_is_not_shown() {
        let none = json!({});
        assert_eq!(
            text_of("assistant", "Done.\n\n_Sources: /home/a/secret.txt_", &none),
            Some(("assistant", "Done.".to_owned()))
        );
        assert_eq!(
            text_of("assistant", "<think>private</think>Yes.", &none),
            Some(("assistant", "Yes.".to_owned()))
        );
        assert_eq!(
            text_of(
                "user",
                "Look\n\nAttached file: /srv/u/.octipus/attachments/x/plan.pdf",
                &none
            ),
            Some(("owner", "Look".to_owned()))
        );
        let files = json!({"attachments": [{"filename": "a.pdf"}, {"filename": "b.png"}]});
        assert_eq!(text_of("user", "Attached: a.pdf, b.png", &files), None);
        assert_eq!(
            text_of("user", &format!("{FROM_GUEST}hello"), &none),
            Some(("guest", "hello".to_owned()))
        );
        let token = "x".repeat(43);
        let shown = text_of(
            "assistant",
            &format!("See https://o.example/api/media/public/{token} and /guest#{token}"),
            &none,
        );
        assert!(shown.is_some_and(|(_, t)| !t.contains(&token) && t.contains("[removed]")));
    }

    #[test]
    fn a_title_cut_inside_an_artifact_route_still_loses_the_name() {
        for cut in ["e", "emb", "exp", "da"] {
            let title = format!("see https://o.example/a/quarterly-board/{cut}");
            let shown = shown_title(&title).unwrap_or(None).unwrap_or_default();
            assert!(!shown.contains("quarterly-board"), "{title} gave {shown}");
        }
        assert_eq!(
            shown_title("why does src/a/lib.rs fail").unwrap_or(None),
            Some("why does src/a/lib.rs fail".to_owned())
        );
    }
}
