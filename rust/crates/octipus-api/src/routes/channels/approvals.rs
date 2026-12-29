//! Agent approvals in chat (src/channels/approval-prompts.ts): posted in the
//! chat of the session that raised them, answered by a typed reply there.
//!
//! Where an approval goes: a group-channel thread (a prompt without the
//! details) while the channel is active; the user's own chat or an approved
//! shared destination (with the details, through the durable delivery queue,
//! kind `approval`); for a background run, each of the owner's own chats.
//! A typed reply answers only the newest approval posted in that chat (and
//! thread) for that user; where others read along only a bare yes/no counts.
//!
//! The "posted" book is per process (approvals live in this process); the
//! pending set is read from `agent_approvals`, whose rows of earlier boots
//! are expired at start.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use serde_json::{Value, json};
use sqlx::PgPool;

use super::delivery::{self, EXTERNAL};
use super::registry::{self, Outbound};
use crate::AppState;
use crate::approvals::{Decision, Responder};

/// The chat id approvals forwarded to the owner's own chats are filed under.
const OWNER_CHATS: &str = "\u{1}owner";
/// How long a closed approval still catches a late reply in its chat.
const LATE_REPLY_WINDOW_MS: i64 = 6 * 60 * 60 * 1000;
/// Sessions with no chat of their own: their runs were started by the server.
const BACKGROUND: [&str; 5] = ["heartbeat", "hook", "cron", "monitor", "schedule"];

/// Channels an approval is posted in: never mail, where no typed yes or no
/// counts.
fn takes_approvals(kind: &str) -> bool {
    EXTERNAL.contains(&kind) && kind != "email"
}

/// `PostedApproval`.
#[derive(Debug, Clone)]
struct Posted {
    request_id: String,
    channel_type: String,
    channel_id: String,
    thread: Option<String>,
    shared: bool,
    options: Option<Vec<String>>,
    gate: bool,
    closed_at: Option<i64>,
    /// When it was recorded (ms): a reply answers the newest prompt, approval or permission.
    shown_at: i64,
    /// Record order ([`seen`]): a reply only answers prompts recorded before it came in.
    seq: u64,
}

static POSTED: LazyLock<Mutex<HashMap<String, Vec<Posted>>>> = LazyLock::new(Mutex::default);
/// Last `Posted::seq` handed out.
static SEQ: AtomicU64 = AtomicU64::new(0);

/// The newest prompt recorded so far: taken when a reply comes in, before
/// any await, so a prompt recorded while the reply is handled is never
/// chosen for it (KI #68).
pub(crate) fn seen() -> u64 {
    SEQ.load(Ordering::SeqCst)
}

/// `attended`: the sessions whose chat a user is talking in right now, with
/// how many messages hold each.
static ATTENDED: LazyLock<Mutex<HashMap<String, Held>>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Held {
    messages: usize,
    /// The channel and chat the session is carried on from, when it is not
    /// the session's own ([`super::continues`]).
    from: Option<(String, String)>,
}

/// Held by the dispatcher while it handles a message for a session
/// (`attendChat`): an approval raised meanwhile is posted in that chat even
/// when it is shared, without its details. Dropping it releases the hold.
pub(crate) struct Attending(String);

/// `attendChat(sessionId)`.
pub(crate) fn attend_chat(session: &str) -> Attending {
    hold(session, None)
}

/// [`attend_chat`] for a session that has no chat of its own, carried on
/// from `chat`: the user is asked there.
pub(crate) fn attend_chat_from(session: &str, kind: &str, chat: &str) -> Attending {
    hold(session, Some((kind.to_owned(), chat.to_owned())))
}

fn hold(session: &str, from: Option<(String, String)>) -> Attending {
    let mut held = ATTENDED.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = held.entry(session.to_owned()).or_default();
    entry.messages += 1;
    entry.from = from.or(entry.from.take());
    Attending(session.to_owned())
}

/// The channel and chat `session` is being carried on from.
pub(super) fn talking_from(session: &str) -> Option<(String, String)> {
    ATTENDED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(session)
        .and_then(|h| h.from.clone())
}

impl Drop for Attending {
    fn drop(&mut self) {
        let mut held = ATTENDED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = held.get_mut(&self.0) {
            entry.messages -= 1;
            if entry.messages == 0 {
                held.remove(&self.0);
            }
        }
    }
}

fn attended(session: &str) -> bool {
    ATTENDED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(session)
}

fn chat_key(user: &str, kind: &str, chat: &str, thread: Option<&str>) -> String {
    [user, kind, chat, thread.unwrap_or_default()].join("\0")
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

struct PendingSnapshot {
    seen: u64,
    ids: HashSet<String>,
}

/// The approvals still waiting (`getPendingApprovals`). A record added while
/// the read was in flight may be absent from the returned rows.
async fn live(db: &PgPool) -> Result<PendingSnapshot, sqlx::Error> {
    let seen = seen();
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM agent_approvals WHERE status = 'pending'")
            .fetch_all(db)
            .await?;
    Ok(PendingSnapshot {
        seen,
        ids: ids.into_iter().collect(),
    })
}

/// `prune`: close approvals that stopped waiting, drop closed ones past the
/// late-reply window.
fn prune(book: &mut HashMap<String, Vec<Posted>>, live: &PendingSnapshot, now: i64) {
    book.retain(|_, list| {
        for p in list.iter_mut() {
            if p.seq <= live.seen && p.closed_at.is_none() && !live.ids.contains(&p.request_id) {
                p.closed_at = Some(now);
            }
        }
        list.retain(|p| p.closed_at.is_none_or(|c| now - c < LATE_REPLY_WINDOW_MS));
        !list.is_empty()
    });
}

fn record(user: &str, mut entry: Posted, live: &PendingSnapshot) {
    entry.shown_at = now_ms();
    let key = chat_key(
        user,
        &entry.channel_type,
        &entry.channel_id,
        entry.thread.as_deref(),
    );
    let mut book = POSTED.lock().unwrap_or_else(PoisonError::into_inner);
    entry.seq = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    let list = book.entry(key).or_default();
    list.retain(|p| p.request_id != entry.request_id);
    list.push(entry);
    prune(&mut book, live, now_ms());
}

/// Undo `record` for a prompt that did not go out.
fn forget(user: &str, entry: &Posted) {
    let key = chat_key(
        user,
        &entry.channel_type,
        &entry.channel_id,
        entry.thread.as_deref(),
    );
    let mut book = POSTED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(list) = book.get_mut(&key) {
        list.retain(|p| p.request_id != entry.request_id);
        if list.is_empty() {
            book.remove(&key);
        }
    }
}

/// Record `entry`, then `post` it; forget it when nothing went out. Node
/// records right after the send in the same tick; here a reply is handled
/// on another task, so the record must exist before the prompt can be seen,
/// or a reply typed at once finds no prompt and the approval times out.
async fn post_recorded(
    db: &PgPool,
    user: &str,
    entry: Posted,
    post: impl Future<Output = Result<bool, String>>,
) -> Result<(), String> {
    let live = live(db).await.map_err(|e| e.to_string())?;
    if !live.ids.contains(&entry.request_id) {
        return Ok(()); // answered in the web app meanwhile
    }
    record(user, entry.clone(), &live);
    match post.await {
        Ok(true) => Ok(()),
        other => {
            forget(user, &entry);
            other.map(|_| ())
        }
    }
}

fn details(d: &Value) -> String {
    let mut lines = vec![if d["kind"] == "secret" {
        "🔑 **Secret needed**".to_owned()
    } else {
        "⏳ **Approval Required**".to_owned()
    }];
    if let Some(s) = d["summary"].as_str().filter(|s| !s.is_empty()) {
        lines.push(s.to_owned());
    }
    lines.push(String::new());
    lines.push(
        d["question"]
            .as_str()
            .filter(|q| !q.is_empty())
            .unwrap_or("Proceed?")
            .to_owned(),
    );
    if let Some(o) = options_of(d).filter(|o| !o.is_empty()) {
        lines.push(format!("Options: {}", o.join(" / ")));
    }
    lines.join("\n")
}

fn options_of(d: &Value) -> Option<Vec<String>> {
    d["options"].as_array().map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

fn reply_how(d: &Value) -> &'static str {
    if d["kind"] == "secret" {
        "Reply **no** to decline."
    } else if options_of(d).is_some_and(|o| !o.is_empty()) {
        "Reply with one of the options, **yes** to continue, or **no** to cancel."
    } else {
        "Reply **yes** to continue, or **no** to cancel."
    }
}

pub(crate) async fn channels_on(state: &AppState) -> bool {
    match &state.native {
        Some(n) => n.settings().current().await.is_some_and(|s| {
            crate::routes::tool_registry::modules_on(&s.modules_enabled).contains("channels")
        }),
        None => false,
    }
}

/// `announceApproval` for an `agent.approval_required` event (`data` is the
/// event body: requestId, sessionId, kind, summary, question, options).
/// Never fails loudly: the approval stays answerable in the web app.
pub(crate) fn announce(state: Arc<AppState>, user: String, data: Value) {
    tokio::spawn(async move {
        if let Err(error) = announce_now(&state, &user, &data).await {
            tracing::error!(%error, user, "Could not post an approval in chat");
        }
    });
}

type SessionRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
);

async fn announce_now(state: &AppState, user: &str, data: &Value) -> Result<(), String> {
    let e = |e: sqlx::Error| e.to_string();
    if !channels_on(state).await {
        return Ok(());
    }
    let (Some(request), Some(session)) = (data["requestId"].as_str(), data["sessionId"].as_str())
    else {
        return Ok(());
    };
    if !crate::pipeline::workspace::is_uuid(session) {
        return Ok(());
    }
    let db = state.db().map_err(|f| format!("{f:?}"))?;
    // ponytail: `canActInSession(…, 'chat')` is the session's own user here;
    // approvals of shared rooms are not posted in chat.
    let row: Option<SessionRow> = sqlx::query_as(
        "SELECT s.channel_type, s.channel_id, s.group_channel_id::text, s.thread_id,
                coalesce(w.kind = 'shared', false)
         FROM sessions s LEFT JOIN workspaces w ON w.id = s.workspace_id
         WHERE s.id = $1::uuid AND s.user_id = $2::uuid",
    )
    .bind(session)
    .bind(user)
    .fetch_optional(db)
    .await
    .map_err(e)?;
    let Some((kind, chat, group, thread, shared_space)) = row else {
        return Ok(());
    };
    let kind = kind.unwrap_or_default();
    let gate = data["kind"] != "question";
    // A conversation without a chat of its own (a run of the server's,
    // Companion's web chat) is asked where the user carries it on from.
    let from = talking_from(session)
        .filter(|_| !shared_space && group.is_none() && !takes_approvals(&kind));
    let (kind, chat) = match from {
        Some((from, to)) => (from, Some(to)),
        None if BACKGROUND.contains(&kind.as_str()) && !shared_space => {
            return forward_to_owner_chats(db, user, request, data, gate).await;
        }
        None => (kind, chat),
    };
    let Some(chat) = chat.filter(|c| !c.is_empty() && takes_approvals(&kind)) else {
        return Ok(());
    };
    if let Some(group) = group {
        if !group_active(db, &group, &kind, &chat).await.map_err(e)? {
            tracing::info!(
                session,
                chat,
                "Approval from a group thread whose channel is removed or paused — not posted"
            );
            return Ok(());
        }
        let entry = Posted {
            request_id: request.to_owned(),
            channel_type: kind.clone(),
            channel_id: chat.clone(),
            thread: thread.clone(),
            shared: true,
            options: None,
            gate,
            closed_at: None,
            shown_at: 0,
            seq: 0,
        };
        let post = post_without_details(db, user, &kind, &chat, thread.as_deref());
        return post_recorded(db, user, entry, post).await;
    }
    match delivery::allowed(db, user, &kind, &chat).await.map_err(e)? {
        Ok(_) => post_details(db, user, &kind, &chat, data, gate).await?,
        // A shared chat the user is talking in right now: everyone there
        // reads it, so the prompt goes without its details.
        Err(_) if attended(session) => {
            let entry = Posted {
                request_id: request.to_owned(),
                channel_type: kind.clone(),
                channel_id: chat.clone(),
                thread: None,
                shared: true,
                options: None,
                gate,
                closed_at: None,
                shown_at: 0,
                seq: 0,
            };
            let post = post_without_details(db, user, &kind, &chat, None);
            post_recorded(db, user, entry, post).await?;
        }
        Err((reason, _)) => {
            tracing::info!(
                session,
                kind,
                ?reason,
                "Approval not posted in chat: the chat is not the user's own nor an approved destination; it can be answered in the web app"
            );
        }
    }
    Ok(())
}

/// The approval with its details in the user's own chat or an approved
/// destination, queued for retry (kind `approval`) when the send fails.
async fn post_details(
    db: &PgPool,
    user: &str,
    kind: &str,
    chat: &str,
    data: &Value,
    gate: bool,
) -> Result<(), String> {
    let request = data["requestId"].as_str().unwrap_or_default();
    let msg = Outbound::text(format!("{}\n\n{}", details(data), reply_how(data)));
    let meta = json!({ "requestId": request, "kind": if gate { "gate" } else { "question" },
        "options": data.get("options") });
    let entry = Posted {
        request_id: request.to_owned(),
        channel_type: kind.to_owned(),
        channel_id: chat.to_owned(),
        thread: None,
        shared: false,
        options: options_of(data),
        gate,
        closed_at: None,
        shown_at: 0,
        seq: 0,
    };
    // Queued on failure: recorded by `claim_send` when a retry sends it.
    let post = async {
        let (sent, queued) =
            delivery::deliver_durably(db, user, kind, chat, &msg, "approval", true, &meta).await;
        if let Err((reason, error)) = sent {
            let queued = queued.is_some();
            tracing::warn!(
                kind,
                ?reason,
                error,
                queued,
                "Approval could not be posted in chat"
            );
            return Ok(false);
        }
        Ok(true)
    };
    post_recorded(db, user, entry, post).await
}

/// `findGroupChannel` + `isGroupChannelActive`: the session's channel is
/// still enrolled in this chat and its owner active.
pub(crate) async fn group_active(
    db: &PgPool,
    group: &str,
    kind: &str,
    chat: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM group_channels g JOIN users o ON o.id = g.owner_user_id AND o.is_active
           WHERE g.id = $1::uuid AND g.channel_type = $2 AND g.channel_id = $3)",
    )
    .bind(group)
    .bind(kind)
    .bind(chat)
    .fetch_one(db)
    .await
}

/// Where a request comes from, for its text in the user's own chat; never for
/// a group. On one line: in a space someone else chose the name, and it must
/// not read as part of the request.
pub(super) fn in_workspace(name: Option<&str>) -> String {
    name.map(|name| {
        let line = name.split_whitespace().collect::<Vec<_>>().join(" ");
        format!(" in the workspace “{line}”")
    })
    .unwrap_or_default()
}

/// `forwardToOwnerChats`: a background run's approval, to each of the
/// owner's own chats, filed under the owner-chats bucket of its platform.
async fn forward_to_owner_chats(
    db: &PgPool,
    user: &str,
    request: &str,
    data: &Value,
    gate: bool,
) -> Result<(), String> {
    let e = |e: sqlx::Error| e.to_string();
    // `ownerTargets(scope)`: the owner's verified identities.
    let targets: Vec<(String, String)> = sqlx::query_as(
        "SELECT channel_type, external_id FROM channel_identities
          WHERE user_id = $1::uuid AND verified_at IS NOT NULL ORDER BY created_at",
    )
    .bind(user)
    .fetch_all(db)
    .await
    .map_err(e)?;
    let place = in_workspace(data["workspaceName"].as_str());
    let content = format!(
        "{}\n\nThis came from a run in the background{place} (nobody was watching it). {}",
        details(data),
        reply_how(data)
    );
    let meta = json!({ "requestId": request, "kind": if gate { "gate" } else { "question" },
        "options": data.get("options"), "ownerChats": true });
    // Each platform's entry is recorded before its first send (see
    // `post_recorded`) and forgotten when no send to it went out.
    let mut tried: Vec<Posted> = Vec::new();
    let mut platforms = Vec::new();
    for (kind, chat) in targets {
        if !takes_approvals(&kind) {
            continue;
        }
        let live = live(db).await.map_err(e)?;
        if !live.ids.contains(request) {
            break; // answered in the web app meanwhile
        }
        if !matches!(delivery::allowed(db, user, &kind, &chat).await, Ok(Ok(_))) {
            continue;
        }
        if !tried.iter().any(|p| p.channel_type == kind) {
            let entry = Posted {
                request_id: request.to_owned(),
                channel_type: kind.clone(),
                channel_id: OWNER_CHATS.into(),
                thread: None,
                shared: false,
                options: options_of(data),
                gate,
                closed_at: None,
                shown_at: 0,
                seq: 0,
            };
            record(user, entry.clone(), &live);
            tried.push(entry);
        }
        let msg = Outbound::text(content.clone());
        let (sent, queued) =
            delivery::deliver_durably(db, user, &kind, &chat, &msg, "approval", true, &meta).await;
        match sent {
            Ok(_) if !platforms.contains(&kind) => platforms.push(kind),
            Ok(_) => {}
            Err((reason, _)) => {
                tracing::warn!(
                    kind,
                    ?reason,
                    queued = queued.is_some(),
                    "Background approval could not be posted to the owner"
                );
            }
        }
    }
    for entry in tried
        .iter()
        .filter(|p| !platforms.contains(&p.channel_type))
    {
        forget(user, entry);
    }
    Ok(())
}

/// `postWithoutDetails` where others read along: a prompt without the
/// details. True when it was posted.
// ponytail: the adapters have no `sendPrivate` yet, so the details stay in
// the web app — Node's own text for a platform without private messages.
async fn post_without_details(
    db: &PgPool,
    user: &str,
    kind: &str,
    chat: &str,
    thread: Option<&str>,
) -> Result<bool, String> {
    let name: Option<String> = sqlx::query_scalar("SELECT username FROM users WHERE id = $1::uuid")
        .bind(user)
        .fetch_optional(db)
        .await
        .map_err(|e| e.to_string())?;
    let name = name.unwrap_or_else(|| "The requester".into());
    let Some(channel) = registry::get(kind) else {
        return Ok(false);
    };
    let how = super::group::answer_how(kind, thread);
    let msg = Outbound {
        content: format!(
            "⏳ {name}: a step needs your approval. The details are in the Octipus web app, since others can read this chat.\n\nOnly {name} can reply `yes` or `no`, {how}."
        ),
        thread_id: thread.map(str::to_owned),
        reply_to: None,
        attachments: Vec::new(),
    };
    channel.send(chat, &msg).await?;
    Ok(true)
}

// ── Delivery kind `approval` (registerDeliveryKind) ──────────────────────

/// A queued prompt's entry, as `onSent` files it.
fn queued_entry(kind: &str, chat: &str, meta: &Value) -> Option<Posted> {
    if !takes_approvals(kind) {
        return None;
    }
    Some(Posted {
        request_id: meta["requestId"].as_str()?.to_owned(),
        channel_type: kind.to_owned(),
        channel_id: if meta["ownerChats"] == true {
            OWNER_CHATS.into()
        } else {
            chat.to_owned()
        },
        thread: None,
        shared: false,
        options: options_of(meta),
        gate: meta["kind"] != "question",
        closed_at: None,
        shown_at: 0,
        seq: 0,
    })
}

/// `stillWanted` + `onSent`, before the retry's send: `false` when nobody
/// waits for the prompt any more, else the prompt is recorded so a reply
/// typed while it is in flight finds it. One read of the waiting requests
/// does both, so no failure can fall between the check and the record and
/// let the prompt go out unanswerable (KI #68); an error means no send.
/// Undo with `unsent` when the retry did not get it out.
pub(crate) async fn claim_send(
    db: &PgPool,
    user: &str,
    kind: &str,
    chat: &str,
    meta: &Value,
) -> Result<bool, sqlx::Error> {
    let Some(entry) = queued_entry(kind, chat, meta) else {
        return Ok(false);
    };
    let live = live(db).await?;
    if !live.ids.contains(&entry.request_id) {
        return Ok(false);
    }
    record(user, entry, &live);
    Ok(true)
}

/// Undo `claim_send` for a retry that did not get the prompt out.
pub(crate) fn unsent(user: &str, kind: &str, chat: &str, meta: &Value) {
    if let Some(entry) = queued_entry(kind, chat, meta) {
        forget(user, &entry);
    }
}

// ── Replies (tryResolveApprovalFromChannel) ──────────────────────────────

/// A reply in a chat: who wrote it where.
pub(crate) struct Reply<'a> {
    pub(crate) user: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) chat: &'a str,
    /// Group channels only: the thread the reply is in.
    pub(crate) thread: Option<&'a str>,
    pub(crate) text: &'a str,
    pub(crate) has_attachments: bool,
}

/// `lookupKey`: this chat's prompts, else the owner-chats bucket when the
/// reply comes from one of the user's own private chats. Only prompts
/// recorded by `seen` count: a direct approval recorded after the reply came
/// in must not hide the forwarded one it answers (KI #68).
async fn lookup_key(db: &PgPool, r: &Reply<'_>, seen: u64) -> Result<String, sqlx::Error> {
    let own = chat_key(r.user, r.kind, r.chat, r.thread);
    let forwarded = chat_key(r.user, r.kind, OWNER_CHATS, None);
    let (has_own, has_forwarded) = {
        let book = POSTED.lock().unwrap_or_else(PoisonError::into_inner);
        let has = |k: &str| book.get(k).is_some_and(|l| l.iter().any(|p| p.seq <= seen));
        (has(&own), has(&forwarded))
    };
    if has_own || r.thread.is_some() || !has_forwarded {
        return Ok(own);
    }
    let listed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM notification_destinations WHERE channel_type = $1 AND channel_id = $2)",
    )
    .bind(r.kind)
    .bind(r.chat)
    .fetch_one(db)
    .await?;
    let owned = delivery::allowed(db, r.user, r.kind, r.chat).await?.is_ok();
    Ok(if owned && !listed { forwarded } else { own })
}

/// `answerFor`: `(approved, response, option)`, or `None` when the text is
/// not an answer.
fn answer_for(text: &str, entry: &Posted) -> Option<(bool, String, Option<String>)> {
    if entry.shared {
        let bare = super::group::bare_reply(text)?;
        return Some((bare == "yes", bare.to_owned(), None));
    }
    let typed = text.trim().trim_end_matches(['.', '!']).to_lowercase();
    if let Some(option) = entry
        .options
        .iter()
        .flatten()
        .find(|o| o.trim().to_lowercase() == typed)
    {
        let declines = entry.gate && approval_denies(option);
        return Some((!declines, option.clone(), Some(option.clone())));
    }
    let approved = octipus_agent::pipeline_stops::reply_answer(text)?;
    Some((approved, text.trim().to_owned(), None))
}

/// `approvalAnswer(option) === 'deny'`.
fn approval_denies(option: &str) -> bool {
    static DENY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(deny|reject|no|stop|cancel|abort|don'?t)\b")
            .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    static APPROVE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(approve|yes|go\s*ahead|proceed|confirm|accept|lgtm|ship\s*it)\b")
            .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    let o = option.trim();
    !APPROVE.is_match(o) && DENY.is_match(o)
}

/// The newest open approval waiting in a chat when a reply came in, with
/// the bucket it was found in: the reply is bound to it.
pub(crate) struct Shown {
    key: String,
    entry: Posted,
}

impl Shown {
    /// When it was recorded (ms).
    pub(crate) fn at(&self) -> i64 {
        self.entry.shown_at
    }
}

/// What else waits in the chat, after an answer.
fn more(waiting: usize) -> String {
    match waiting {
        0 => String::new(),
        1 => " (1 more approval waiting here.)".into(),
        n => format!(" ({n} more approvals waiting here.)"),
    }
}

/// `tryResolveApprovalFromChannel`: answer the approval `shown` (from
/// [`newest_shown`]) posted in this chat (and thread) for this user, if the
/// message is an answer. Without one, only a closed approval recorded by
/// `seen` (from [`seen`], taken when the reply came in) catches the reply,
/// as a late notice: an approval raised after the reply came in is never
/// answered by it. True when the message was consumed.
pub(crate) async fn try_resolve(
    state: &AppState,
    r: &Reply<'_>,
    shown: Option<Shown>,
    seen: u64,
) -> Result<bool, String> {
    let e = |e: sqlx::Error| e.to_string();
    let db = state.db().map_err(|f| format!("{f:?}"))?;
    if r.has_attachments {
        return Ok(false);
    }
    let (key, entry) = if let Some(Shown { key, entry }) = shown {
        (key, entry)
    } else {
        let key = lookup_key(db, r, seen).await.map_err(e)?;
        if !POSTED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&key)
        {
            return Ok(false);
        }
        let live = live(db).await.map_err(e)?;
        let entry = {
            let mut book = POSTED.lock().unwrap_or_else(PoisonError::into_inner);
            prune(&mut book, &live, now_ms());
            book.get(&key)
                .and_then(|l| {
                    l.iter()
                        .rev()
                        .find(|p| p.closed_at.is_some() && p.seq <= seen)
                })
                .cloned()
        };
        let Some(entry) = entry else {
            return Ok(false);
        };
        (key, entry)
    };
    let Some((approved, response, option)) = answer_for(r.text, &entry) else {
        return Ok(false);
    };
    let outcome = state
        .approvals
        .decide(
            state,
            &entry.request_id,
            Responder::Owner(r.user),
            approved,
            Some(&response),
        )
        .await
        .map_err(|f| format!("{f:?}"))?;
    // A "yes" does not answer a request for a secret; a "no" after it still can.
    let open = matches!(outcome, Decision::Refused(_))
        && state.approvals.secret(&entry.request_id, r.user).is_some();
    // One late notice per chat for approvals already posted when the reply arrived.
    let waiting = {
        let mut book = POSTED.lock().unwrap_or_else(PoisonError::into_inner);
        let rest: Vec<Posted> = book
            .get(&key)
            .into_iter()
            .flatten()
            .filter(|p| {
                (open || p.request_id != entry.request_id)
                    && (entry.closed_at.is_none() || p.closed_at.is_none() || p.seq > seen)
            })
            .cloned()
            .collect();
        let waiting = rest
            .iter()
            .filter(|p| p.closed_at.is_none() && p.request_id != entry.request_id)
            .count();
        if rest.is_empty() {
            book.remove(&key);
        } else {
            book.insert(key, rest);
        }
        waiting
    };
    let content = match (outcome, approved, option) {
        (Decision::Resolved(_), true, Some(o)) => format!("Chose \"{o}\". Continuing..."),
        (Decision::Resolved(_), true, None) => "Approved. Continuing...".into(),
        (Decision::Resolved(_), false, Some(o)) => format!("Chose \"{o}\": the step will not run."),
        (Decision::Resolved(_), false, None) => "Declined.".into(),
        (Decision::Refused(why), ..) => why,
        (Decision::Missing | Decision::Settled, ..) => {
            "That approval was already answered elsewhere or has expired; nothing was changed."
                .into()
        }
    };
    // A forwarded approval is confirmed in the chat the reply came from.
    let chat = if entry.channel_id == OWNER_CHATS {
        r.chat
    } else {
        &entry.channel_id
    };
    let msg = Outbound {
        content: content + &more(waiting),
        thread_id: entry.thread.clone(),
        reply_to: None,
        attachments: Vec::new(),
    };
    confirm(&entry.channel_type, chat, &msg).await;
    Ok(true)
}

/// `newestApprovalPostedAt`: the newest open approval waiting in this chat
/// for this user that was recorded by `seen` (from [`seen`], taken when the
/// reply came in), if any. The choice is made after the database reads, so
/// without `seen` an approval recorded during them would be picked.
pub(crate) async fn newest_shown(
    state: &AppState,
    r: &Reply<'_>,
    seen: u64,
) -> Result<Option<Shown>, String> {
    let db = state.db().map_err(|f| format!("{f:?}"))?;
    let key = lookup_key(db, r, seen).await.map_err(|e| e.to_string())?;
    if !POSTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&key)
    {
        return Ok(None);
    }
    let live = live(db).await.map_err(|e| e.to_string())?;
    let mut book = POSTED.lock().unwrap_or_else(PoisonError::into_inner);
    prune(&mut book, &live, now_ms());
    let entry = book
        .get(&key)
        .and_then(|l| {
            l.iter()
                .rev()
                .find(|p| p.closed_at.is_none() && p.seq <= seen)
        })
        .cloned();
    Ok(entry.map(|entry| Shown { key, entry }))
}

/// The answer's confirmation in the chat; a failure is only logged.
async fn confirm(kind: &str, chat: &str, msg: &Outbound) {
    let Some(channel) = registry::get(kind) else {
        tracing::warn!(
            kind,
            "Could not confirm an approval reply: channel not running"
        );
        return;
    };
    if let Err(error) = channel.send(chat, msg).await {
        tracing::warn!(%error, kind, "Could not confirm an approval reply in the chat");
    }
}

/// Test seam: whether any prompt is recorded. The record precedes the send,
/// so a fake platform sees it set when the prompt reaches it.
#[cfg(test)]
pub(crate) fn any_posted() -> bool {
    POSTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .any(|v| !v.is_empty())
}

/// Test seam (`_resetApprovalPromptsForTests`).
#[cfg(test)]
pub(crate) fn forget_all() {
    POSTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(shared: bool, options: Option<Vec<&str>>, gate: bool) -> Posted {
        Posted {
            request_id: "r".into(),
            channel_type: "telegram".into(),
            channel_id: "42".into(),
            thread: None,
            shared,
            options: options.map(|o| o.into_iter().map(str::to_owned).collect()),
            gate,
            closed_at: None,
            shown_at: 0,
            seq: 0,
        }
    }

    #[test]
    fn queued_questions_keep_owner_scope_and_reject_invalid_request_ids() {
        for meta in [json!({}), json!({ "requestId": 42 })] {
            assert!(queued_entry("telegram", "42", &meta).is_none());
        }

        let meta = json!({
            "requestId": "request-68",
            "ownerChats": true,
            "kind": "question",
            "options": ["No preference", "Ship it"]
        });
        let Some(entry) = queued_entry("telegram", "42", &meta) else {
            panic!("valid question metadata did not produce an approval entry");
        };
        assert_eq!(entry.request_id, "request-68");
        assert_eq!(entry.channel_id, OWNER_CHATS);
        assert_eq!(
            answer_for("no preference", &entry),
            Some((true, "No preference".into(), Some("No preference".into())))
        );
    }

    #[test]
    fn typed_replies_answer_like_node() {
        let shared = entry(true, None, true);
        assert_eq!(answer_for("yes", &shared), Some((true, "yes".into(), None)));
        assert_eq!(answer_for("go ahead and ship", &shared), None);
        let own = entry(false, Some(vec!["Ship it", "Stop Pipeline"]), true);
        assert_eq!(
            answer_for("ship it.", &own),
            Some((true, "Ship it".into(), Some("Ship it".into())))
        );
        assert_eq!(
            answer_for("stop pipeline", &own),
            Some((false, "Stop Pipeline".into(), Some("Stop Pipeline".into())))
        );
        assert_eq!(
            answer_for("yes, go", &own),
            Some((true, "yes, go".into(), None))
        );
        assert_eq!(answer_for("Cancel my 3pm with Bob", &own), None);
        let question = entry(false, Some(vec!["No preference"]), false);
        assert_eq!(
            answer_for("no preference", &question),
            Some((true, "No preference".into(), Some("No preference".into())))
        );
    }

    #[test]
    fn closed_approvals_leave_after_the_late_reply_window() {
        let mut book = HashMap::from([("k".to_owned(), vec![entry(false, None, true)])]);
        let live = PendingSnapshot {
            seen: 0,
            ids: HashSet::new(),
        };
        prune(&mut book, &live, 1_000);
        assert_eq!(book["k"][0].closed_at, Some(1_000));
        prune(&mut book, &live, 1_000 + LATE_REPLY_WINDOW_MS);
        assert!(book.is_empty());
    }

    #[test]
    fn expiring_a_closed_prompt_preserves_the_pending_prompt_in_the_same_chat() {
        let closed = entry(false, None, true);
        let pending = Posted {
            request_id: "pending".into(),
            ..entry(false, None, true)
        };
        let mut book = HashMap::from([("chat".to_owned(), vec![closed, pending])]);
        let live = PendingSnapshot {
            seen: 0,
            ids: HashSet::from(["pending".to_owned()]),
        };
        let closed_at = 1_000;

        prune(&mut book, &live, closed_at);
        prune(&mut book, &live, closed_at + LATE_REPLY_WINDOW_MS - 1);
        assert_eq!(book["chat"].len(), 2);
        assert_eq!(book["chat"][0].closed_at, Some(closed_at));

        prune(&mut book, &live, closed_at + LATE_REPLY_WINDOW_MS);
        assert_eq!(book["chat"].len(), 1);
        assert_eq!(book["chat"][0].request_id, "pending");
        assert_eq!(book["chat"][0].closed_at, None);
    }

    #[test]
    fn pending_snapshot_leaves_approvals_recorded_after_its_cutoff_open_issue68() {
        let known = Posted {
            seq: 10,
            ..entry(false, None, true)
        };
        let later = Posted {
            request_id: "later".into(),
            seq: 11,
            ..entry(false, None, true)
        };
        let mut book = HashMap::from([("chat".to_owned(), vec![known, later])]);
        let mut pending = PendingSnapshot {
            seen: 10,
            ids: HashSet::new(),
        };

        prune(&mut book, &pending, 1_000);
        assert_eq!(book["chat"][0].closed_at, Some(1_000));
        assert_eq!(book["chat"][1].closed_at, None);

        pending.seen = 11;
        prune(&mut book, &pending, 1_001);
        assert_eq!(book["chat"][0].closed_at, Some(1_000));
        assert_eq!(book["chat"][1].closed_at, Some(1_001));
    }
}
