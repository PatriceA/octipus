//! Inbound routing shared by the adapters: the linked-account lookup
//! (`ChannelBindingManager.findUserByExternalId`), link codes
//! (`createPendingLink`), and the `umi.on('message')` turn of
//! src/channels/index.ts for a direct chat: resolve the channel session,
//! run the root agent's turn, send the channel-shaped reply.
//!
//! A reply to an approval posted in the chat answers it first
//! (`super::approvals`); attachments go through [`super::media`] before the
//! turn, and the files the turn made go out with its reply.
//!
//! Not ported here: reactions and the stall feedback.

use std::sync::Arc;

use octipus_agent::service::{MessageOptions, SteerAttempt, is_session_control_message};
use sqlx::PgPool;

use super::registry::{Channel, Outbound};
use crate::AppState;

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const LINK_CODE_TTL_MINUTES: i32 = 15;

/// `LINK_HELP`: the welcome of an unlinked chat.
pub(crate) const WELCOME: &str = "Welcome! Please link your account:\n1. Send /link here to get a link code\n2. Enter the code in the web UI at Settings → Channels";
pub(crate) const ALREADY_LINKED: &str = "Your account is already linked!";
pub(crate) const HELLO: &str = "Hello! I am your AI assistant. How can I help you today?";

/// `Your link code: …` as the adapters send it.
pub(crate) fn link_reply(code: &str) -> String {
    format!(
        "Your link code: *{code}*\n\nEnter this code in the web UI at Settings → Channels within 15 minutes."
    )
}

/// `findUserByExternalId`: the local account a chat is linked to.
pub(crate) async fn find_user(
    db: &PgPool,
    kind: &str,
    external: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row = identity(db, kind, external).await?;
    Ok(match row {
        Some((id, k)) if k == "local" => Some(id),
        Some((id, _)) => {
            tracing::warn!(kind, external, user_id = %id, "Channel binding names a remote member; treating it as unlinked");
            None
        }
        None => legacy_owner(db, kind, external).await?,
    })
}

async fn identity(
    db: &PgPool,
    kind: &str,
    external: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT c.user_id::text, u.kind FROM channel_identities c JOIN users u ON u.id = c.user_id
          WHERE c.channel_type = $1 AND c.external_id = $2 LIMIT 1",
    )
    .bind(kind)
    .bind(external)
    .fetch_optional(db)
    .await
}

async fn legacy_owner(
    db: &PgPool,
    kind: &str,
    external: &str,
) -> Result<Option<String>, sqlx::Error> {
    // Escaped IDs cannot be prefiltered on the serialized JSON. Older rows
    // may contain either a JSON array or a string containing the array.
    let needle = (!external
        .chars()
        .any(|c| matches!(c, '"' | '\\' | '\0'..='\u{1f}')))
    .then_some(external);
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id::text, channel_bindings::text FROM users
         WHERE kind = 'local' AND channel_bindings IS NOT NULL
           AND ($1::text IS NULL OR strpos(channel_bindings::text, $1) > 0)",
    )
    .bind(needle)
    .fetch_all(db)
    .await?;
    let mut owner = None;
    for (id, text) in rows {
        let mut bindings: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        if let Some(serialized) = bindings.as_str() {
            bindings = serde_json::from_str(serialized).unwrap_or_default();
        }
        let binding = bindings.as_array().and_then(|entries| {
            entries.iter().find(|entry| {
                entry["channelType"].as_str() == Some(kind)
                    && entry["channelUserId"].as_str() == Some(external)
                    && entry["isVerified"].as_bool() == Some(true)
            })
        });
        if let Some(binding) = binding {
            if owner.is_some() {
                tracing::warn!(kind, "Legacy channel binding has multiple owners");
                return Ok(None);
            }
            owner = Some((id, binding["channelUserName"].as_str().map(str::to_owned)));
        }
    }
    let Some((id, handle)) = owner else {
        return Ok(None);
    };
    match sqlx::query(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, external_handle, verified_at)
         VALUES ($1::uuid, $2, $3, $4, now()) ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(kind)
    .bind(external)
    .bind(handle)
    .execute(db)
    .await
    {
        Ok(result) if result.rows_affected() == 0 => {
            // A concurrent link won. Recheck the authoritative owner.
            Ok(identity(db, kind, external).await?.and_then(|(id, kind)| {
                (kind == "local").then_some(id)
            }))
        }
        Ok(_) => Ok(Some(id)),
        Err(err) => {
            tracing::warn!(kind, error = %err, "Could not backfill legacy channel binding");
            Ok(Some(id))
        }
    }
}

fn random_code() -> String {
    let bytes = uuid::Uuid::new_v4();
    bytes
        .as_bytes()
        .iter()
        .take(6)
        .map(|b| char::from(CODE_ALPHABET[usize::from(*b) % CODE_ALPHABET.len()]))
        .collect()
}

/// `createPendingLink`: a fresh 6-character code, valid 15 minutes.
pub(crate) async fn link_code(
    db: &PgPool,
    kind: &str,
    external: &str,
    handle: Option<&str>,
) -> Result<String, String> {
    for _ in 0..5 {
        let code = random_code();
        let done = sqlx::query(
            "INSERT INTO channel_link_codes (code, channel_type, external_id, external_handle, expires_at)
             VALUES ($1, $2, $3, $4, now() + make_interval(mins => $5))",
        )
        .bind(&code)
        .bind(kind)
        .bind(external)
        .bind(handle)
        .bind(LINK_CODE_TTL_MINUTES)
        .execute(db)
        .await;
        match done {
            Ok(_) => {
                tracing::info!(kind, external, "Channel link code issued");
                return Ok(code);
            }
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505") => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Could not generate a unique link code after 5 attempts".into())
}

/// `splitMessage(text, maxLen)` in UTF-16 units: paragraph, then line, then hard cut.
pub(crate) fn split_message(text: &str, max: usize) -> Vec<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max {
        return vec![text.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut rest: &[u16] = &units;
    let last_index = |hay: &[u16], needle: &[u16], from: usize| -> Option<usize> {
        let top = from.min(hay.len().saturating_sub(needle.len()));
        (0..=top).rev().find(|&i| hay[i..].starts_with(needle))
    };
    while !rest.is_empty() {
        if rest.len() <= max {
            chunks.push(String::from_utf16_lossy(rest));
            break;
        }
        let split = last_index(rest, &[10, 10], max)
            .filter(|&i| i > 0)
            .map(|i| i + 2)
            .or_else(|| {
                last_index(rest, &[10], max)
                    .filter(|&i| i > 0)
                    .map(|i| i + 1)
            })
            .unwrap_or(max);
        chunks.push(String::from_utf16_lossy(&rest[..split]));
        rest = &rest[split..];
    }
    chunks
}

/// `summarizeForChannel` without the inline-UI fallback: think blocks and
/// code blocks out, a pointer to the web UI in their place.
#[expect(clippy::expect_used, reason = "static patterns")]
pub(crate) fn for_channel(response: &str) -> String {
    static THINK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?is)<think(?:ing)?>.*?</think(?:ing)?>").expect("static regex")
    });
    static CODE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?s)```.*?```").expect("static regex"));
    static BLANKS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\n{3,}").expect("static regex"));
    let text = THINK.replace_all(response, "");
    let blocks = CODE.find_iter(&text).count();
    let text = CODE.replace_all(&text, "");
    let text = BLANKS.replace_all(&text, "\n\n").trim().to_owned();
    let text = if blocks > 0 {
        let plural = if blocks > 1 {
            format!("{blocks} code blocks")
        } else {
            "a code block".to_owned()
        };
        if text.is_empty() {
            format!("_(Response contained {plural} — view full output in the web UI.)_")
        } else {
            format!("{text}\n\n_(Response included {plural} — view full output in the web UI.)_")
        }
    } else {
        text
    };
    if text.is_empty() {
        "_(Response contained only code — view in the web UI.)_".into()
    } else {
        text
    }
}

/// `resolveSession('<type>-<chat>', user, type)`: the user's active
/// personal chat session for this chat, or a new one in their default
/// workspace.
pub(crate) async fn resolve_session(
    db: &PgPool,
    user: &str,
    kind: &str,
    chat: &str,
) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM sessions WHERE user_id = $1::uuid AND channel_type = $2 AND channel_id = $3
           AND status = 'active' AND group_channel_id IS NULL AND kind <> 'room'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user)
    .bind(kind)
    .bind(chat)
    .fetch_optional(db)
    .await
    .map_err(e)?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let ws = crate::pipeline::workspace::ensure_personal_default(db, user)
        .await
        .map_err(e)?;
    let id: String = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title, status)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, 'active') RETURNING id::text",
    )
    .bind(user)
    .bind(&ws)
    .bind(kind)
    .bind(chat)
    .bind(format!("{kind} conversation"))
    .fetch_one(db)
    .await
    .map_err(e)?;
    tracing::info!(session_id = %id, kind, chat, workspace_id = %ws, "Created new session for channel");
    Ok(id)
}

/// A linked user's direct message.
pub(crate) struct Inbound {
    pub(crate) chat: String,
    pub(crate) user: String,
    pub(crate) text: String,
    pub(crate) message_id: Option<String>,
    /// The message this one is a direct reply to (in Slack and Mattermost,
    /// the thread it is written in).
    pub(crate) in_reply_to: Option<String>,
    /// The photo, document or voice note it carries.
    pub(crate) attachments: Vec<super::media::Attachment>,
}

/// The `umi.on('message')` turn of a direct chat.
pub(crate) async fn route(state: Arc<AppState>, channel: Arc<dyn Channel>, msg: Inbound) {
    let kind = channel.kind();
    // Taken before any await: what the user could see when they wrote.
    let arrived = Arrived {
        at: chrono::Utc::now(),
        prompts: super::permission_prompts::waiting(&approval_reply(&msg, kind)),
    };
    let mut continued = Continued::default();
    let result = answer(&state, &channel, &msg, arrived, &mut continued).await;
    match result {
        Ok(Some(out)) => {
            if let Err(err) =
                send_answer(&state, &channel, &msg, &out, continued.session.as_deref()).await
            {
                tracing::error!(%err, kind, "Failed to process channel message");
            }
        }
        Ok(None) => {}
        Err(err) => {
            tracing::error!(%err, kind, "Failed to process channel message");
            let sorry = Outbound {
                thread_id: continued.thread,
                ..Outbound::text(
                    "Sorry, I encountered an error processing your message. Please try again later.",
                )
            };
            let _ = channel.send(&msg.chat, &sorry).await;
        }
    }
}

/// When a message came in, and the prompts that were waiting for it then.
struct Arrived {
    at: chrono::DateTime<chrono::Utc>,
    prompts: super::permission_prompts::Waiting,
}

/// The message as an answer to a prompt posted in its chat.
fn approval_reply<'a>(msg: &'a Inbound, kind: &'a str) -> super::approvals::Reply<'a> {
    super::approvals::Reply {
        user: &msg.user,
        kind,
        chat: &msg.chat,
        thread: None,
        text: &msg.text,
        has_attachments: !msg.attachments.is_empty(),
    }
}

/// What a reply to a routine's message carries on.
#[derive(Default)]
struct Continued {
    /// The routine's session, once the turn's answer belongs to it.
    session: Option<String>,
    /// True when Companion is handling the reply on behalf of the originating session.
    via_companion: bool,
    /// The thread the answer goes into (Slack, Mattermost).
    thread: Option<String>,
}

enum Destination {
    Session { id: String, routed: bool },
    Answer(Option<&'static str>),
}

async fn destination(
    state: &AppState,
    msg: &Inbound,
    kind: &str,
    prompts: super::permission_prompts::Waiting,
    continued: &mut Continued,
) -> Result<Destination, String> {
    use super::continues::ReplyTarget;

    let db = state.db().map_err(|e| e.to_string())?;
    let routine = match msg.in_reply_to.as_deref() {
        Some(message) => super::continues::session(db, kind, &msg.user, &msg.chat, message)
            .await
            .map_err(|e| e.to_string())?,
        None => None,
    };
    // A reply to a notification belongs to its session. It must not be used
    // to answer a separate permission prompt in this chat.
    if let Some(target) = routine {
        if matches!(kind, "slack" | "mattermost") {
            continued.thread.clone_from(&msg.in_reply_to);
        }
        return Ok(match target {
            ReplyTarget::Active(session) => {
                let companion = if msg.attachments.is_empty()
                    && !octipus_models::js::trim(&msg.text).starts_with('/')
                {
                    companion_for_chat(db, msg, kind, Some(&session)).await?
                } else {
                    None
                };
                continued.via_companion = companion.is_some();
                continued.session = Some(session.clone());
                Destination::Session {
                    id: companion.unwrap_or(session),
                    routed: true,
                }
            }
            ReplyTarget::Inactive => Destination::Answer(Some(
                "That session is no longer active. Resume it in Octipus to continue.",
            )),
            ReplyTarget::Legacy => Destination::Answer(Some(
                "This older notification cannot be linked to this chat. Open the original session in Octipus to continue.",
            )),
        });
    }

    let reply = approval_reply(msg, kind);
    match super::permission_prompts::resolve_waiting(state, &reply, prompts).await {
        Ok(true) => return Ok(Destination::Answer(None)),
        Ok(false) => {}
        Err(error) => tracing::warn!(%error, kind, "Could not read an approval reply"),
    }

    if let Some(companion) = companion_for_chat(db, msg, kind, None).await? {
        return Ok(Destination::Session {
            id: companion,
            routed: true,
        });
    }
    resolve_session(db, &msg.user, kind, &msg.chat)
        .await
        .map(|id| Destination::Session { id, routed: false })
}

async fn companion_for_chat(
    db: &PgPool,
    msg: &Inbound,
    kind: &str,
    source: Option<&str>,
) -> Result<Option<String>, String> {
    // A mail turn is restricted (no session tools), and its text is content,
    // not the owner typing: Companion never takes it.
    if kind == "email" {
        return Ok(None);
    }
    if !super::delivery::owns_chat(db, &msg.user, kind, &msg.chat)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(None);
    }
    super::continues::companion(db, &msg.user, source)
        .await
        .map_err(|e| e.to_string())
}

/// Check the origin again at admission, when a queued reply can reach a model.
fn recheck_companion(
    state: &Arc<AppState>,
    origin: &str,
    destination: &str,
    user: &str,
) -> octipus_agent::service::BeforeStart {
    let (origin, destination, user) = (origin.to_owned(), destination.to_owned(), user.to_owned());
    let state = Arc::clone(state);
    Arc::new(move || {
        let (origin, destination, user, state) = (
            origin.clone(),
            destination.clone(),
            user.clone(),
            Arc::clone(&state),
        );
        Box::pin(async move {
            let db = state.db().map_err(|error| error.to_string())?;
            let controller = super::continues::companion(db, &user, Some(&origin))
                .await
                .map_err(|error| error.to_string())?;
            if controller.as_deref() != Some(&destination) {
                return Err("The original session's channel routing changed. Reply to the notification again.".into());
            }
            Ok(())
        })
    })
}

/// Binds approvals to this chat while the turn holds the session queue.
/// Never to mail: a mail turn is unattended and no prompt is mailed.
fn attendance(
    kind: &'static str,
    session: &str,
    chat: &str,
    routed: bool,
) -> Option<octipus_agent::service::BeginAttendance> {
    if kind == "email" {
        return None;
    }
    let (session, chat) = (session.to_owned(), chat.to_owned());
    Some(Arc::new(move || {
        let held: Box<dyn Send> = Box::new(if routed {
            super::approvals::attend_chat_from(&session, kind, &chat)
        } else {
            super::approvals::attend_chat(&session)
        });
        Box::pin(std::future::ready(held))
    }))
}

/// Runs the message as a turn and returns what to send back.
async fn answer(
    state: &Arc<AppState>,
    channel: &Arc<dyn Channel>,
    msg: &Inbound,
    arrived: Arrived,
    continued: &mut Continued,
) -> Result<Option<Outbound>, String> {
    let kind = channel.kind();
    let reply_to = msg.message_id.clone();
    let (session, routed) = match destination(state, msg, kind, arrived.prompts, continued).await? {
        Destination::Session { id, routed } => (id, routed),
        Destination::Answer(text) => {
            return Ok(text.map(|text| Outbound {
                thread_id: continued.thread.clone(),
                reply_to,
                ..Outbound::text(text)
            }));
        }
    };
    let Some(host) = state.agents.get() else {
        return Err("the agent runtime is not running in this process".into());
    };
    let thread = continued.thread.clone();
    channel.typing(&msg.chat).await;
    // A voice note gets a spoken reply.
    let voice_in = msg.attachments.iter().any(super::media::is_audio);
    let ctx = super::media::Ctx {
        state,
        channel,
        user: &msg.user,
        chat: &msg.chat,
        session: &session,
        reply_to: reply_to.as_deref(),
        thread: thread.as_deref(),
    };
    // `/steer <text>` (S9): into the running turn, or it runs as its own.
    let text = match steer_first(host, channel, msg, &session, thread.as_deref()).await {
        Ok(text) => text,
        Err(said) => return Ok(said),
    };
    let Some(prepared) = super::media::prepare(&ctx, text, msg.attachments.clone()).await else {
        return Ok(None);
    };
    let attendance = attendance(kind, &session, &msg.chat, routed);
    let origin = continued
        .session
        .as_deref()
        .filter(|_| continued.via_companion);
    let closing = origin.map(|origin| {
        format!("This owner message is a direct reply to a notification from session {origin}. Use that session as the subject of their reply. Read it for context. If the owner asks for action, follow the normal approvals and act through that existing session.")
    });
    let prepare = origin.map(|origin| recheck_companion(state, origin, &session, &msg.user));
    let reply_origin = origin.map(|origin| octipus_agent::service::ReplyOrigin {
        session: origin.to_owned(),
        channel: kind.to_owned(),
        chat: msg.chat.clone(),
        thread: thread.clone(),
    });
    let turn = host
        .service
        .handle_message(
            &session,
            &msg.user,
            &prepared.text,
            MessageOptions {
                channel: Some(kind.to_owned()),
                attached_files: prepared.files,
                closing,
                sent_at: Some(arrived.at),
                internal: octipus_agent::service::InternalTurn {
                    attendance,
                    prepare,
                    reply_to: reply_origin,
                    ..Default::default()
                },
                ..MessageOptions::default()
            },
        )
        .await;
    Ok(match turn {
        Ok(r) if r.response.is_empty() => None,
        Ok(r) => {
            let media = super::media::turn_media(&r.media).await;
            let attachments =
                super::media::with_spoken_reply(&ctx, voice_in, media, &r.response).await;
            Some(Outbound {
                content: for_channel(&r.response),
                thread_id: thread,
                reply_to,
                attachments,
            })
        }
        Err(_) => Some(Outbound {
            content: "Not run: /stop dropped this message while it waited for the previous one."
                .into(),
            thread_id: thread,
            reply_to,
            ..Outbound::default()
        }),
    })
}

/// Sends a turn's answer. One that carried a routine's session on can be
/// replied to as well.
async fn send_answer(
    state: &AppState,
    channel: &Arc<dyn Channel>,
    msg: &Inbound,
    out: &Outbound,
    session: Option<&str>,
) -> Result<(), String> {
    let Some(session) = session else {
        return channel.send(&msg.chat, out).await.map(drop);
    };
    let sent = super::continues::send_parts(channel.as_ref(), &msg.chat, out).await?;
    let db = state.db().map_err(|e| e.to_string())?;
    super::continues::remember(db, channel.kind(), &msg.user, &msg.chat, &sent, session)
        .await
        .map_err(|e| e.to_string())
}

/// The answer to a `/steer` with nothing after it.
pub(crate) const STEER_USAGE: &str = "Usage: /steer <message> sends the message into the turn that is running now. Without /steer, a message waits for the turn and runs after it.";

/// The text after `/steer` (also `/steer@bot`, as Telegram sends it in a
/// menu), or `None` when the message is not a `/steer`.
pub(crate) fn steer_text(text: &str) -> Option<&str> {
    let t = text.trim_start();
    let head = t.get(..6)?;
    if !head.eq_ignore_ascii_case("/steer") {
        return None;
    }
    let mut rest = &t[6..];
    if let Some(bot) = rest.strip_prefix('@') {
        rest = bot.find(char::is_whitespace).map_or("", |at| &bot[at..]);
    }
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest)
}

/// A `/steer` before the message runs. `Err` ends here with the answer
/// (steered, or nothing after the command); `Ok` is the text that runs as
/// the message, after the sender was told why it was not steered.
async fn steer_first(
    host: &crate::agent_host::AgentHost,
    channel: &Arc<dyn Channel>,
    msg: &Inbound,
    session: &str,
    thread: Option<&str>,
) -> Result<String, Option<Outbound>> {
    let answer = |content: String| Outbound {
        content,
        reply_to: msg.message_id.clone(),
        thread_id: thread.map(str::to_owned),
        ..Outbound::default()
    };
    let kind = channel.kind();
    // A mail's text is content: it has no commands (CHANNELS.md, Email).
    let steer = steer_text(&msg.text)
        .map(str::trim)
        .filter(|_| kind != "email");
    let Some(steer) = steer else {
        return Ok(msg.text.clone());
    };
    if steer.is_empty() {
        return Err(Some(answer(STEER_USAGE.into())));
    }
    // A command runs as a command does (`/stop` at once), never as a steer.
    if steer.starts_with('/') || is_session_control_message(steer) {
        return Ok(steer.to_owned());
    }
    let attempt = if msg.attachments.is_empty() {
        host.service
            .steer_from(session, &msg.user, steer, kind)
            .await
    } else {
        SteerAttempt::no(
            host.service.has_running_root(session),
            "A message with files is never steered.",
        )
    };
    let (note, runs) = steer_answer(&attempt);
    let note = note.map(answer);
    if !runs {
        return Err(note);
    }
    if let Some(note) = note
        && let Err(err) = channel.send(&msg.chat, &note).await
    {
        tracing::warn!(%err, kind, "Could not say that a steer waits for the turn");
    }
    Ok(steer.to_owned())
}

/// What the sender of a `/steer` is told, and whether the message still
/// runs as its own turn: `(None, true)` when no turn ran, as it then simply
/// runs and its answer says the rest.
pub(crate) fn steer_answer(attempt: &SteerAttempt) -> (Option<String>, bool) {
    match (&attempt.steered, &attempt.reason) {
        (true, None) => (
            Some("Steered: the running turn reads it at its next step.".into()),
            false,
        ),
        (true, Some(why)) => (Some(format!("Steered, but: {why}")), false),
        (false, why) if attempt.running => (
            Some(format!(
                "Not steered: {} It runs as its own message after the current turn.",
                why.as_deref().unwrap_or("the running turn cannot take it.")
            )),
            true,
        ),
        (false, _) => (None, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_prefers_paragraphs_then_lines() {
        assert_eq!(split_message("short", 10), vec!["short"]);
        assert_eq!(split_message("aaaa\n\nbbbb", 8), vec!["aaaa\n\n", "bbbb"]);
        assert_eq!(split_message("aaaa\nbbbbbb", 8), vec!["aaaa\n", "bbbbbb"]);
        assert_eq!(split_message("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        let parts = split_message(&"x".repeat(9000), 4096);
        assert_eq!(
            parts
                .iter()
                .map(|p| p.encode_utf16().count())
                .collect::<Vec<_>>(),
            [4096, 4096, 808]
        );
    }

    #[test]
    fn channel_text_drops_code_and_thinking() {
        assert_eq!(for_channel("<think>x</think>Hi"), "Hi");
        assert_eq!(
            for_channel("Done\n```rs\nfn x(){}\n```"),
            "Done\n\n_(Response included a code block — view full output in the web UI.)_"
        );
        assert_eq!(
            for_channel("```a```\n```b```"),
            "_(Response contained 2 code blocks — view full output in the web UI.)_"
        );
        assert_eq!(for_channel("a\n\n\n\nb"), "a\n\nb");
    }

    #[test]
    fn link_codes_use_the_unambiguous_alphabet() {
        let c = random_code();
        assert_eq!(c.len(), 6);
        assert!(c.bytes().all(|b| CODE_ALPHABET.contains(&b)));
    }

    #[test]
    fn steer_takes_the_text_after_the_command() {
        assert_eq!(
            steer_text("/steer use the other file"),
            Some(" use the other file")
        );
        assert_eq!(steer_text("  /STEER  stop there"), Some("  stop there"));
        assert_eq!(steer_text("/steer@octipus_bot go on"), Some(" go on"));
        assert_eq!(steer_text("/steer"), Some(""));
        assert_eq!(steer_text("/steering wheel"), None);
        assert_eq!(steer_text("please /steer"), None);
        assert_eq!(steer_text("/stop"), None);
    }

    #[test]
    fn a_steer_says_what_became_of_it() {
        let steered = SteerAttempt {
            steered: true,
            running: true,
            ..SteerAttempt::no(true, "")
        };
        let steered = SteerAttempt {
            reason: None,
            ..steered
        };
        assert!(matches!(steer_answer(&steered), (Some(n), false) if n.starts_with("Steered:")));
        let ended = SteerAttempt {
            reason: Some("it may not have been acted on.".into()),
            ..steered.clone()
        };
        assert!(
            matches!(steer_answer(&ended), (Some(n), false) if n.contains("may not have been"))
        );
        let waits = SteerAttempt::no(
            true,
            "The running turn is another member's; this message waits its turn.",
        );
        assert!(
            matches!(steer_answer(&waits), (Some(n), true) if n.starts_with("Not steered: The running"))
        );
        // No turn: it runs, and its answer says the rest.
        assert_eq!(
            steer_answer(&SteerAttempt::no(
                false,
                "No turn is running in this session."
            )),
            (None, true)
        );
    }
}
