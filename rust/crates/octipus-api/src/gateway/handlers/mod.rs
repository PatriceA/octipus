//! The c2s message handler of the dark gateway: Node's `wireMessageHandler`
//! (src/core/gateway/message-handler.ts). It routes every authenticated
//! message the hub does not answer itself (`ping`, `subscribe`,
//! `unsubscribe`):
//!
//! - the WS6 scope check (`frameScopeError`) first, for every frame;
//! - space and room frames to [`RoomFrames`] (3j-3b-4), unchanged;
//! - `agent.stop`, `session.stop`, `replay`, `permission.respond`,
//!   `approval.respond`, `voice.set` and `remote.frame` here;
//! - `chat.send`, `chat.steer` and `chat.interject` to the installed
//!   [`ChatFrames`] (the [`AgentService`] of the process).
//!
//! The pending snapshot (`readPendingSnapshot`) and the close hook (room and
//! space presence, voice mode) are installed with the handler
//! ([`install`]).
//!
//! - `doc.join`, `doc.update`, `doc.awareness` and `doc.leave` to the live
//!   document hub ([`crate::collab_host`], e9093200), one connection's in
//!   frame order.
//!
//! - `command` to the slash-command registry ([`commands`], f70ad975).
//!
//! The chat frames answer `NO_HANDLER` until an [`AgentService`] is
//! installed; `router` installs the agent host's (c9764a53).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use base64::Engine;

use octipus_agent::agent_manager::{AgentManager, AgentStatus};
use octipus_agent::hub::NewEvent;
use octipus_agent::permissions::{PermissionManager, bridge_permissions};
use octipus_agent::service::{
    AgentService, ChatConnection, ChatSend, RootAgentFactory, SessionTurns,
};
use octipus_agent::session_workspace::name_workspaces;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

pub(crate) mod commands;
pub(crate) mod compaction;
mod intake;
pub(crate) mod side_question;

use super::connections::error_frame;
use super::{BoxFut, ConnectionContext, Gateway, MessageHandler, PendingSnapshotProvider};
use crate::AppState;
use crate::collab_host::Docs;
use crate::routes::rooms::RoomFrames;

/// How often the live documents' deadlines (save debounce, re-index,
/// cursor expiry, warm expiry) are serviced.
const DOC_MAINTAIN_EVERY: Duration = Duration::from_millis(200);

/// `Buffer.from(text, 'base64')`: padding optional.
const B64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// `agent.maxConcurrentAgents` of the dark process's own (idle) manager.
const MAX_AGENTS: usize = 10;

/// `API_SCOPES.CHAT` / `API_SCOPES.ADMIN`.
const SCOPE_CHAT: &str = "api:chat";
const SCOPE_ADMIN: &str = "api:admin";

/// Frames that drive the agent or answer its prompts (`CHAT_FRAMES`).
const CHAT_FRAMES: [&str; 13] = [
    "chat.send",
    "chat.interject",
    "chat.steer",
    "chat.queue.list",
    "chat.queue.edit",
    "chat.queue.cancel",
    "chat.queue.reorder",
    "chat.queue.promote",
    "chat.steer.restart",
    "command",
    "permission.respond",
    "approval.respond",
    "voice.set",
];

/// Frames [`RoomFrames`] answers (`isRoomFrame`).
const ROOM_FRAMES: [&str; 7] = [
    "space.subscribe",
    "room.subscribe",
    "room.unsubscribe",
    "room.post",
    "room.read",
    "room.typing",
    "room.cancel_queued",
];

/// Sends a frame to the connection a message came from.
type Reply = Box<dyn Fn(Value) + Send + Sync>;

/// The chat half of the handler: the process's [`AgentService`].
pub trait ChatFrames: Send + Sync {
    /// `handleChatSend` (and `handleChatSteer`, a text-only send).
    fn chat_send(
        self: Arc<Self>,
        conn: ChatConnection,
        send: ChatSend,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()>;

    /// `/btw` (`chat.interject` with `aside`).
    fn chat_aside(
        self: Arc<Self>,
        conn: ChatConnection,
        session_id: String,
        question: String,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()>;

    /// `handleChatInterject`.
    fn chat_interject(
        self: Arc<Self>,
        conn: ChatConnection,
        session_id: String,
        content: String,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()>;

    /// `/stop`'s share of the queue: drop the owner's waiting turns of the
    /// session and cancel their kept messages. `None`: the caller drops the
    /// waiting turns itself.
    fn stop_queued(self: Arc<Self>, _session_id: &str, _owner: &str) -> Option<usize> {
        None
    }

    /// `chat.queue.*` (steering v2, S6): the caller's queued messages.
    fn chat_queue(
        self: Arc<Self>,
        _conn: ChatConnection,
        frame: Value,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move {
            reply(
                json!({"type": "chat.queue.result", "op": frame["type"], "sessionId": frame["sessionId"],
                "result": "missing", "reason": "Queued messages are not kept on this server."}),
            );
        })
    }

    /// One spoken turn of a phone call's assistant (`handleMessage(…,
    /// 'phone', …, { spoken: true })`): the turn's final text.
    fn phone_turn(
        self: Arc<Self>,
        _session_id: String,
        _user_id: String,
        _text: String,
    ) -> BoxFut<'static, Result<String, String>> {
        Box::pin(async { Err("This agent service does not take phone turns.".to_owned()) })
    }
}

impl<F: RootAgentFactory + 'static> ChatFrames for AgentService<F> {
    fn stop_queued(self: Arc<Self>, session_id: &str, owner: &str) -> Option<usize> {
        Some(AgentService::stop_queued(&self, session_id, owner))
    }

    fn chat_queue(
        self: Arc<Self>,
        conn: ChatConnection,
        frame: Value,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move { AgentService::chat_queue(&self, &conn, &frame, &*reply).await })
    }

    fn phone_turn(
        self: Arc<Self>,
        session_id: String,
        user_id: String,
        text: String,
    ) -> BoxFut<'static, Result<String, String>> {
        Box::pin(async move {
            let opts = octipus_agent::service::MessageOptions {
                channel: Some(crate::routes::voice::PHONE_CHANNEL.to_owned()),
                spoken: true,
                ..Default::default()
            };
            self.handle_message(&session_id, &user_id, &text, opts)
                .await
                .map(|r| r.response)
                .map_err(|e| e.to_string())
        })
    }

    fn chat_send(
        self: Arc<Self>,
        conn: ChatConnection,
        send: ChatSend,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move { AgentService::chat_send(&self, &conn, send, &*reply).await })
    }

    fn chat_aside(
        self: Arc<Self>,
        conn: ChatConnection,
        session_id: String,
        question: String,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move {
            AgentService::chat_aside(&self, &conn, &session_id, &question, &*reply).await;
        })
    }

    fn chat_interject(
        self: Arc<Self>,
        conn: ChatConnection,
        session_id: String,
        content: String,
        reply: Box<dyn Fn(Value) + Send + Sync>,
    ) -> BoxFut<'static, ()> {
        Box::pin(async move {
            AgentService::chat_interject(&self, &conn, &session_id, &content, &*reply).await;
        })
    }
}

/// `scopesSatisfy`: no scopes is a full session; `api:admin` covers all.
fn scopes_satisfy(granted: &[String], required: &str) -> bool {
    granted.is_empty() || granted.iter().any(|s| s == SCOPE_ADMIN || s == required)
}

/// `mentionsOctipus`: `/(^|[^\w@])@octipus\b(?!@)/i`.
pub(crate) fn mentions_octipus(content: &str) -> bool {
    const NAME: &[u8] = b"@octipus";
    let b = content.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    (0..b.len().saturating_sub(NAME.len() - 1)).any(|i| {
        b[i..i + NAME.len()].eq_ignore_ascii_case(NAME)
            && (i == 0 || !(word(b[i - 1]) || b[i - 1] == b'@'))
            && b.get(i + NAME.len()).is_none_or(|&c| !word(c) && c != b'@')
    })
}

/// Does a `room.post` ask Octipus (an answer to a view, or a non-command
/// that is addressed or mentions it)?
fn post_asks_octipus(m: &Value) -> bool {
    // A `remote.frame` carries its frame unvalidated: non-string content
    // never asks, as in Node's `typeof inner.content === 'string'`.
    m.get("inlineUi").is_some_and(|v| !v.is_null())
        || m["content"].as_str().is_some_and(|content| {
            !content.trim().starts_with('/')
                && (m["addressed"] == Value::Bool(true) || mentions_octipus(content))
        })
}

/// `frameScopeError`: why a connection signed in with a scoped API token may
/// not send `m`, or `None`.
pub(crate) fn frame_scope_error(scopes: &[String], m: &Value) -> Option<String> {
    if scopes_satisfy(scopes, SCOPE_CHAT) {
        return None;
    }
    let kind = m["type"].as_str().unwrap_or_default();
    let drives = match kind {
        // A frame for another install is judged as the frame it carries.
        "remote.frame" => m["frame"]["type"] == "room.post" && post_asks_octipus(&m["frame"]),
        "room.post" => post_asks_octipus(m),
        _ => CHAT_FRAMES.contains(&kind),
    };
    drives.then(|| format!("API token missing required scope \"{SCOPE_CHAT}\""))
}

fn is_uuid(s: &str) -> bool {
    uuid::Uuid::try_parse(s).is_ok_and(|_| s.len() == 36)
}

/// The c2s dispatcher installed on the dark gateway.
pub struct Dispatcher {
    state: Weak<AppState>,
    me: Weak<Dispatcher>,
    rooms: RoomFrames,
    /// The agents and turns of this process (shared with the
    /// [`AgentService`] once one is installed).
    agents: AgentManager,
    /// The process's one `PermissionManager`, bridged onto the Hub and the
    /// agents: a resolution here wakes the waiting agent and publishes
    /// `permission.resolved`.
    permissions: Arc<PermissionManager>,
    turns: SessionTurns,
    chat: OnceLock<Arc<dyn ChatFrames>>,
    /// `/model` overrides of a session's root model, by `(session, user)`
    /// (`session-model-override.ts`, in memory as in Node).
    model_overrides: Mutex<HashMap<(String, String), String>>,
    /// `(session, user)` pairs in voice mode (`AgentService.setVoiceMode`).
    // ponytail: kept here until the voice gate of `handleMessage` is ported
    // (b04ea41d deviation); it then moves into the AgentService.
    voice: Mutex<HashSet<(String, String)>>,
    /// `voice.set` frames run one after another in arrival order (each
    /// waits for the one before), so an `on` then `off` of one tab cannot
    /// overtake each other across the session lookup.
    // ponytail: one chain for all connections; per connection if voice.set
    // ever becomes frequent.
    voice_tail: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// The live document hub, built on first use; only with `gateway` and
    /// `notes` dark.
    docs: tokio::sync::OnceCell<Option<Arc<Docs>>>,
    docs_enabled: bool,
    gateway: OnceLock<Weak<Gateway>>,
    /// Each connection's last `doc.*` frame: the next one waits for it
    /// (Node's per-note mutex queues them in arrival order).
    doc_tails: Mutex<HashMap<String, tokio::sync::oneshot::Receiver<()>>>,
    /// Each connection's last message per chat: the next one waits until it
    /// is taken in (queued, steered or refused), not until its turn ends.
    chat_tails: Mutex<HashMap<String, ChatTails>>,
}

/// Per chat of one connection: the last message on its way.
type ChatTails = HashMap<String, ChatTail>;

struct ChatTail {
    /// Told when it is taken in, or gone.
    taken_in: tokio::sync::oneshot::Receiver<()>,
    user: String,
    /// The stops of the chat while messages were on their way.
    stops: Arc<AtomicU64>,
}

/// A message's place among those its connection sent to the chat.
#[derive(Default)]
struct ChatPlace {
    before: Option<tokio::sync::oneshot::Receiver<()>>,
    /// The chat's stops, and how many there were when it was sent.
    stops: (Arc<AtomicU64>, u64),
}

/// How long a message waits for the one before it: a chat with a message
/// that hangs goes on.
const TAKEN_IN_WITHIN: Duration = Duration::from_secs(10);

impl ChatPlace {
    async fn wait(&mut self) {
        // Err inside: the earlier message ended without an answer; go on.
        if let Some(before) = self.before.take()
            && tokio::time::timeout(TAKEN_IN_WITHIN, before).await.is_err()
        {
            tracing::warn!("A chat message goes ahead of one that is not taken in yet");
        }
    }

    fn stopped(&self) -> bool {
        self.stops.0.load(Ordering::SeqCst) != self.stops.1
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a session id is to a connection.
enum SessionAccess {
    /// Not a stored session (a fresh client id or a channel-style id).
    Absent,
    /// The caller's own personal session.
    Own,
    /// Another user's, or a room's (`canActInSession(…, 'chat')`).
    Refused,
}

impl Dispatcher {
    pub(crate) fn new(
        state: &Arc<AppState>,
        agents: AgentManager,
        permissions: Arc<PermissionManager>,
        turns: SessionTurns,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            state: Arc::downgrade(state),
            me: me.clone(),
            rooms: RoomFrames::new(state),
            agents,
            permissions,
            turns,
            chat: OnceLock::new(),
            model_overrides: Mutex::default(),
            voice: Mutex::default(),
            voice_tail: Mutex::default(),
            docs: tokio::sync::OnceCell::new(),
            // The live document hub behind space notes; on whenever both
            // groups are (all of them by default, D14).
            docs_enabled: state.is_dark("gateway") && state.is_dark("notes"),
            gateway: OnceLock::new(),
            doc_tails: Mutex::default(),
            chat_tails: Mutex::default(),
        })
    }

    /// The live document hub of this front (`getDocHub()`), when `gateway`
    /// and `notes` are dark. Built from the settings snapshot on first use.
    pub async fn docs(&self) -> Option<Arc<Docs>> {
        if !self.docs_enabled {
            return None;
        }
        self.docs
            .get_or_init(|| async {
                let (state, db) = self.db().ok()?;
                let gw = self.gateway.get()?.clone();
                let max_frame = gw.upgrade()?.max_frame_bytes().unwrap_or(262_144);
                let settings = self.settings().await.ok()?;
                match crate::collab_host::build(
                    db,
                    Arc::downgrade(&state),
                    gw,
                    &settings,
                    max_frame,
                ) {
                    Ok(docs) => Some(Arc::new(docs)),
                    Err(err) => {
                        tracing::error!(%err, "Live documents are off: invalid limits");
                        None
                    }
                }
            })
            .await
            .clone()
    }

    /// The hub, only if it was built (shutdown flush, maintenance).
    #[must_use]
    pub fn built_docs(&self) -> Option<Arc<Docs>> {
        self.docs.get().cloned().flatten()
    }

    /// `doc.join` / `doc.update` / `doc.awareness` / `doc.leave`.
    async fn doc_frame(
        &self,
        gw: &Gateway,
        id: &str,
        ctx: &ConnectionContext,
        m: &Value,
    ) -> Result<(), String> {
        let Some(docs) = self.docs().await else {
            no_handler(gw, id, m["type"].as_str().unwrap_or_default());
            return Ok(());
        };
        let note = m["noteId"].as_str().unwrap_or_default();
        let user = &ctx.user_id;
        let bytes = |key: &str| m[key].as_str().map(|s| B64.decode(s).unwrap_or_default());
        let out = match m["type"].as_str().unwrap_or_default() {
            "doc.join" => {
                let vector = bytes("stateVector");
                docs.join(id, user, note, m["epoch"].as_str(), vector.as_deref())
                    .await
            }
            "doc.update" => {
                let epoch = m["epoch"].as_str().unwrap_or_default();
                docs.update(id, user, note, epoch, &bytes("update").unwrap_or_default())
                    .await
            }
            "doc.awareness" => {
                docs.awareness(id, user, note, &bytes("update").unwrap_or_default())
                    .await
            }
            _ => docs.leave(id, note).await,
        };
        out.map_err(|e| e.to_string())
    }

    /// The agents of this process (`getAgentManager()`).
    pub(crate) fn agents(&self) -> &AgentManager {
        &self.agents
    }

    /// The turn queues of this process, which `/stop` empties.
    pub(crate) fn turns(&self) -> &SessionTurns {
        &self.turns
    }

    /// The process's permission manager (`getPermissionManager()`).
    #[must_use]
    pub fn permissions(&self) -> &Arc<PermissionManager> {
        &self.permissions
    }

    /// The process's agent service, once installed.
    #[must_use]
    pub fn chat(&self) -> Option<Arc<dyn ChatFrames>> {
        self.chat.get().cloned()
    }

    /// Install the process's agent service for the chat frames.
    pub fn set_chat(&self, chat: Arc<dyn ChatFrames>) {
        let _ = self.chat.set(chat);
    }

    /// Is `session` in voice mode for `user`?
    #[must_use]
    pub fn voice_mode(&self, session: &str, user: &str) -> bool {
        lock(&self.voice).contains(&(session.to_owned(), user.to_owned()))
    }

    fn db(&self) -> Result<(Arc<AppState>, PgPool), String> {
        let state = self.state.upgrade().ok_or("front shut down")?;
        let db = state.db().map_err(|e| e.to_string())?.clone();
        Ok((state, db))
    }

    /// The `getConfig()` snapshot of the native settings.
    async fn settings(&self) -> Result<Arc<crate::pipeline::settings::Settings>, String> {
        let state = self.state.upgrade().ok_or("front shut down")?;
        let native = state.native.as_ref().ok_or("no database")?;
        native
            .settings()
            .current()
            .await
            .ok_or_else(|| "no settings snapshot".to_owned())
    }

    async fn session_access(&self, session: &str, user: &str) -> Result<SessionAccess, String> {
        if !is_uuid(session) {
            return Ok(SessionAccess::Absent);
        }
        let (_, db) = self.db()?;
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT user_id::text, kind FROM sessions WHERE id = $1::uuid")
                .bind(session)
                .fetch_optional(&db)
                .await
                .map_err(|e| e.to_string())?;
        Ok(match row {
            None => SessionAccess::Absent,
            Some((owner, kind)) if owner == user && kind != "room" => SessionAccess::Own,
            Some(_) => SessionAccess::Refused,
        })
    }

    /// `sessionAccessError`: refused only for an existing session the caller
    /// may not chat in.
    async fn may_use_session(&self, session: &str, user: &str) -> Result<bool, String> {
        Ok(!matches!(
            self.session_access(session, user).await?,
            SessionAccess::Refused
        ))
    }

    fn publish(gw: &Gateway, kind: &str, user: &str, session: &str, payload: Value) {
        gw.hub().publish_event(NewEvent::new(
            kind,
            format!("user:{user}"),
            Some(user),
            Some(session),
            payload,
        ));
    }

    /// Drop the user's waiting turns of the session, and cancel their kept
    /// messages when the chat service keeps them (S5).
    pub(crate) fn drop_queued(&self, session: &str, user: &str) -> usize {
        // First: a message still on its way then drops itself.
        for chats in lock(&self.chat_tails).values() {
            if let Some(tail) = chats.get(session).filter(|t| t.user == user) {
                tail.stops.fetch_add(1, Ordering::SeqCst);
            }
        }
        self.chat
            .get()
            .and_then(|chat| Arc::clone(chat).stop_queued(session, user))
            .unwrap_or_else(|| self.turns.cancel_queued(session, Some(user), None))
    }

    /// `handleAgentStop`.
    fn agent_stop(&self, gw: &Gateway, id: &str, ctx: &ConnectionContext, agent_id: &str) {
        let Some(agent) = self
            .agents
            .get(agent_id)
            .filter(|a| a.context().user_id == ctx.user_id)
        else {
            gw.send_to_connection(
                id,
                &error_frame("AGENT_NOT_FOUND", "Agent not found", Map::new()),
            );
            return;
        };
        let actx = agent.context();
        // ponytail: `recordCompanionOwnerStop` is not ported (no Rust
        // companion owner-stop writer yet; same gap as b04ea41d's restart).
        let stops_turn = actx.root
            && agent.status() == AgentStatus::Running
            && self.turns.is_running(&actx.session_id);
        let dropped = if stops_turn {
            self.drop_queued(&actx.session_id, &ctx.user_id)
        } else {
            0
        };
        self.agents.stop(agent_id, true, Some(&ctx.user_id));
        let mut payload = json!({"agentId": agent_id, "stoppedBy": ctx.user_id, "root": actx.root});
        if dropped > 0 {
            payload["droppedQueued"] = json!(dropped);
        }
        Self::publish(gw, "agent.stopped", &ctx.user_id, &actx.session_id, payload);
    }

    /// `handleSessionStop`.
    async fn session_stop(
        &self,
        gw: &Gateway,
        id: &str,
        ctx: &ConnectionContext,
        session: &str,
    ) -> Result<(), String> {
        if !self.may_use_session(session, &ctx.user_id).await? {
            gw.send_to_connection(
                id,
                &error_frame("SESSION_NOT_FOUND", "Session not found", Map::new()),
            );
            return Ok(());
        }
        // First: a turn that has no agent yet stops when it gets one.
        let turn = self.turns.stop_running(&ctx.user_id, Some(session)).len();
        let running: Vec<_> = self
            .agents
            .turn_agents(session)
            .into_iter()
            .filter(|a| a.context().user_id == ctx.user_id && !a.status().is_terminal())
            .collect();
        let root = running.iter().find(|a| a.context().root).map(|a| a.id());
        let dropped = self.drop_queued(session, &ctx.user_id);
        for agent in &running {
            self.agents.stop(&agent.id(), true, Some(&ctx.user_id));
        }
        let mut payload = json!({
            "sessionId": session, "stopped": running.len().max(turn), "droppedQueued": dropped,
            "stoppedBy": ctx.user_id,
        });
        if let Some(root) = root {
            payload["rootAgentId"] = json!(root);
        }
        Self::publish(gw, "session.stopped", &ctx.user_id, session, payload);
        Ok(())
    }

    /// `handleReplay`.
    async fn replay(
        &self,
        gw: &Gateway,
        id: &str,
        ctx: &ConnectionContext,
        m: &Value,
    ) -> Result<(), String> {
        let session = m["sessionId"].as_str().unwrap_or_default();
        if !matches!(
            self.session_access(session, &ctx.user_id).await?,
            SessionAccess::Own
        ) {
            gw.send_to_connection(
                id,
                &error_frame("SESSION_NOT_FOUND", "Session not found", Map::new()),
            );
            return Ok(());
        }
        let Some(after) = m["afterEventId"].as_str().filter(|a| !a.is_empty()) else {
            gw.send_to_connection(
                id,
                &json!({"type": "replay", "sessionId": session, "events": [], "gap": true}),
            );
            return Ok(());
        };
        let replay = gw.hub().bus().replay_since(session, Some(after));
        let events: Vec<Value> = replay
            .events
            .iter()
            .filter(|e| e.event.user_id.as_deref() == Some(ctx.user_id.as_str()))
            .map(octipus_agent::hub::GatewayEvent::to_json)
            .collect();
        gw.send_to_connection(
            id,
            &json!({"type": "replay", "sessionId": session, "events": events, "gap": replay.gap}),
        );
        Ok(())
    }

    /// `handlePermissionRespond`.
    async fn permission_respond(
        &self,
        gw: &Arc<Gateway>,
        id: &str,
        ctx: &ConnectionContext,
        m: &Value,
    ) {
        let request = m["requestId"].as_str().unwrap_or_default();
        let resolution = m["resolution"].as_str();
        let pm = &self.permissions;
        let resolved = if m["approved"] == Value::Bool(true) {
            pm.approve(request, &ctx.user_id, resolution).await
        } else {
            pm.deny(request, &ctx.user_id, None).await
        }
        .map_err(|e| e.to_string());
        match resolved {
            Ok(true) => {}
            Ok(false) => {
                gw.send_to_connection(
                    id,
                    &error_frame(
                        "PERMISSION_ERROR",
                        "That permission request is no longer pending (already answered, or expired).",
                        Map::new(),
                    ),
                );
                // Another client may have answered first: reconcile this one.
                if let Err(e) = gw.send_pending_snapshot(id).await {
                    tracing::error!(err = %e, connection_id = id, "pending snapshot failed");
                }
            }
            Err(e) => {
                tracing::error!(err = %e, connection_id = id, request, "Permission respond error");
                gw.send_to_connection(id, &error_frame("PERMISSION_ERROR", &e, Map::new()));
            }
        }
    }

    /// `handleVoiceSet`.
    async fn voice_set(
        &self,
        gw: &Gateway,
        id: &str,
        ctx: &ConnectionContext,
        m: &Value,
    ) -> Result<(), String> {
        let session = m["sessionId"].as_str().unwrap_or_default();
        let on = m["on"] == Value::Bool(true);
        if !self.may_use_session(session, &ctx.user_id).await? {
            gw.send_to_connection(
                id,
                &error_frame("SESSION_NOT_FOUND", "Session not found", Map::new()),
            );
            return Ok(());
        }
        if on
            && !self
                .settings()
                .await?
                .modules_enabled
                .iter()
                .any(|m| m == "voice")
        {
            gw.send_to_connection(
                id,
                &error_frame(
                    "FORBIDDEN",
                    "Voice is switched off on this install",
                    Map::new(),
                ),
            );
            return Ok(());
        }
        // The awaits above let a close run first. The live context is read
        // and changed under the voice lock (lock order: voice, then the
        // registry), which the close hook also holds for its check, so a
        // closed connection never turns voice mode on and a close never
        // misses a hold set before it.
        let user = &ctx.user_id;
        let mut voice = lock(&self.voice);
        if !on {
            let cleared = gw
                .with_context(id, |c| {
                    let held = c.voice_session_id.as_deref() == Some(session);
                    if held {
                        c.voice_session_id = None;
                    }
                    held
                })
                .unwrap_or(false);
            if cleared && !voice_held_elsewhere(gw, user, id, session) {
                voice.remove(&voice_key(session, user));
            }
            return Ok(());
        }
        // A connection closed during the awaits: Node's handler would not
        // have run for it; nothing to activate.
        let Some(previous) =
            gw.with_context(id, |c| c.voice_session_id.replace(session.to_owned()))
        else {
            return Ok(());
        };
        if let Some(prev) = previous.filter(|p| p != session)
            && !voice_held_elsewhere(gw, user, id, &prev)
        {
            voice.remove(&voice_key(&prev, user));
        }
        voice.insert(voice_key(session, user));
        Ok(())
    }

    /// `handleRemoteFrame`: forwarded over this process's visitor pool
    /// ([`crate::federation`]).
    async fn remote_frame(
        &self,
        id: &str,
        ctx: &ConnectionContext,
        m: &Value,
    ) -> Result<(), String> {
        let mode = self.settings().await?;
        let visits = matches!(
            mode.service.get("federation.mode").and_then(Value::as_str),
            Some("visit" | "both")
        );
        let state = self.state.upgrade().ok_or("front shut down")?;
        state
            .federation_visitor()
            .remote_frame(id, &ctx.user_id, visits, m)
            .await
    }

    fn chat_connection(ctx: &ConnectionContext) -> ChatConnection {
        ChatConnection {
            connection_id: ctx.connection_id.clone(),
            user_id: ctx.user_id.clone(),
            client_type: ctx.client_type.clone(),
        }
    }

    /// The place of a `chat.send` or `chat.steer` behind the connection's
    /// message before it in the same chat, and its `reply`, which lets the
    /// next one go on once the message is taken in, or when it is dropped. A
    /// command that reaches the chat at once and a side question neither wait
    /// nor hold.
    fn after_earlier_messages(
        &self,
        conn: &ChatConnection,
        message: &Value,
        reply: Reply,
    ) -> (ChatPlace, Reply) {
        let content = message["content"].as_str().unwrap_or_default();
        if message["type"] == "chat.interject"
            || octipus_agent::service::is_session_control_message(content)
        {
            return (ChatPlace::default(), reply);
        }
        let session = message["sessionId"].as_str().unwrap_or_default();
        let (done, next) = tokio::sync::oneshot::channel::<()>();
        let place = {
            let mut tails = lock(&self.chat_tails);
            let chats = tails.entry(conn.connection_id.clone()).or_default();
            // Only chats with a message still on its way are kept.
            chats.retain(|_, tail| {
                matches!(
                    tail.taken_in.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                )
            });
            let earlier = chats.remove(session);
            let (before, stops) = earlier.map(|t| (t.taken_in, t.stops)).unzip();
            let stops = stops.unwrap_or_default();
            let tail = ChatTail {
                taken_in: next,
                user: conn.user_id.clone(),
                stops: Arc::clone(&stops),
            };
            chats.insert(session.to_owned(), tail);
            let so_far = stops.load(Ordering::SeqCst);
            ChatPlace {
                before,
                stops: (stops, so_far),
            }
        };
        let done = Mutex::new(Some(done));
        let reply: Reply = Box::new(move |v| {
            let taken_in = v["type"] == "chat.delivery";
            reply(v);
            if taken_in && let Some(done) = lock(&done).take() {
                let _ = done.send(());
            }
        });
        (place, reply)
    }

    fn reply_to(gw: &Arc<Gateway>, id: &str) -> Reply {
        let gw = Arc::downgrade(gw);
        let id = id.to_owned();
        Box::new(move |v| {
            if let Some(gw) = gw.upgrade() {
                gw.send_to_connection(&id, &v);
            }
        })
    }
}

fn voice_key(session: &str, user: &str) -> (String, String) {
    (session.to_owned(), user.to_owned())
}

/// `voiceHeldElsewhere`: another connection of the user holds `session` in
/// voice mode.
fn voice_held_elsewhere(gw: &Gateway, user: &str, id: &str, session: &str) -> bool {
    gw.connections_by_user(user)
        .iter()
        .any(|c| c.connection_id != id && c.voice_session_id.as_deref() == Some(session))
}

/// `handleApprovalRespond`: only the requester answers over the socket.
async fn approval_respond(state: &AppState, gw: &Gateway, id: &str, user: &str, frame: &Value) {
    use crate::approvals::{Decision, NOT_FOUND, Responder};
    let request = frame["requestId"].as_str().unwrap_or_default();
    let answer = state
        .approvals
        .decide(
            state,
            request,
            Responder::Owner(user),
            frame["approved"] == Value::Bool(true),
            frame["response"].as_str(),
        )
        .await;
    let (code, message) = match answer {
        Ok(Decision::Resolved(_)) => return,
        Ok(Decision::Refused(reason)) => ("APPROVAL_EXPIRED", reason),
        Ok(Decision::Missing | Decision::Settled) => ("APPROVAL_NOT_FOUND", NOT_FOUND.into()),
        Err(err) => {
            tracing::warn!(%err, "Could not settle approval");
            ("APPROVAL_ERROR", "Could not settle approval".into())
        }
    };
    gw.send_to_connection(id, &error_frame(code, &message, Map::new()));
}

/// Before a `chat.send` starts its turn: the terminal app picks the id of a
/// conversation itself, so its first message makes the conversation; and the
/// project folder a message names must be the conversation's.
///
/// The web app makes a conversation before its first message. An id it sends
/// that is not stored belongs to a deleted one, which stays deleted.
async fn ready_session(
    state: &AppState,
    conn: &ChatConnection,
    workspace: Option<&str>,
    frame: &Value,
) -> Result<(), (&'static str, String)> {
    let text = |k: &str| {
        frame
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let session = text("sessionId").unwrap_or_default();
    let message = text("content").unwrap_or_default();
    if !is_uuid(session) || octipus_agent::service::is_session_control_message(message) {
        return Ok(());
    }
    let project = text("projectPath");
    if conn.client_type != "webchat" && text("replaces").is_none() {
        let db = state.db().map_err(|e| ("SESSION_ERROR", e.to_string()))?;
        let known: Option<bool> =
            sqlx::query_scalar("SELECT true FROM sessions WHERE id = $1::uuid")
                .bind(session)
                .fetch_optional(db)
                .await
                .map_err(|e| ("SESSION_ERROR", e.to_string()))?;
        if known.is_none() {
            // One of the user's own, as `X-Octipus-Workspace` selects for REST.
            let named = text("workspaceId");
            if let Some(ws) = named {
                let own: Option<bool> = sqlx::query_scalar(
                    "SELECT true FROM workspaces WHERE id::text = lower($1) AND user_id = $2::uuid AND kind = 'personal'",
                )
                .bind(ws)
                .bind(&conn.user_id)
                .fetch_optional(db)
                .await
                .map_err(|e| ("SESSION_ERROR", e.to_string()))?;
                if own.is_none() {
                    return Err(("SESSION_NOT_STARTED", "Workspace not found".into()));
                }
            }
            commands::resolve_session(
                state,
                db,
                session,
                &conn.user_id,
                &conn.client_type,
                named.or(workspace),
                project,
            )
            .await
            .map_err(|e| match e {
                commands::NotStarted::Folder(why) => folder_error(&why),
                commands::NotStarted::Other(why) => ("SESSION_NOT_STARTED", why),
            })?;
        }
    }
    let Some(path) = project else {
        return Ok(());
    };
    crate::project_folder::for_message(state, &conn.user_id, session, path)
        .await
        .map_err(|why| folder_error(&why))
}

/// The `error` frame of a message whose project folder is not taken.
fn folder_error(why: &crate::project_folder::NotAssigned) -> (&'static str, String) {
    use crate::project_folder::NotAssigned;
    let code = match why {
        NotAssigned::Busy(_) => "PROJECT_CONFLICT",
        NotAssigned::Refused(_) => "PROJECT_UNAVAILABLE",
        NotAssigned::Failed(_) => "SESSION_ERROR",
    };
    (code, why.message().to_owned())
}

fn no_handler(gw: &Gateway, id: &str, kind: &str) {
    gw.send_to_connection(
        id,
        &error_frame(
            "NO_HANDLER",
            &format!("No handler for message type: {kind}"),
            Map::new(),
        ),
    );
}

impl MessageHandler for Dispatcher {
    #[allow(clippy::too_many_lines)] // one arm per c2s type, as Node's switch
    fn handle(
        &self,
        gateway: &Arc<Gateway>,
        connection_id: &str,
        context: &ConnectionContext,
        message: Value,
    ) -> Option<BoxFut<'static, Result<(), String>>> {
        let kind = message["type"].as_str().unwrap_or_default().to_owned();
        if let Some(text) = frame_scope_error(&context.scopes, &message) {
            let mut extra = Map::new();
            if kind == "chat.send" {
                extra.insert("sessionId".into(), message["sessionId"].clone());
                if let Some(t) = message.get("turnId").filter(|t| !t.is_null()) {
                    extra.insert("turnId".into(), t.clone());
                }
            }
            gateway.send_to_connection(connection_id, &error_frame("FORBIDDEN", &text, extra));
            return None;
        }
        if ROOM_FRAMES.contains(&kind.as_str()) {
            return self.rooms.handle(gateway, connection_id, context, message);
        }
        match kind.as_str() {
            // Synchronous: no await, so in frame order.
            "agent.stop" => {
                let agent = message["agentId"].as_str().unwrap_or_default();
                self.agent_stop(gateway, connection_id, context, agent);
                return None;
            }
            "chat.send" | "chat.steer" | "chat.interject" if self.chat.get().is_some() => {
                let chat = Arc::clone(self.chat.get()?);
                let conn = Self::chat_connection(context);
                let reply = Self::reply_to(gateway, connection_id);
                let state = self.state.clone();
                let workspace = context.workspace_id.clone();
                // Taken now, in frame order: the message's place in its chat.
                let (mut place, reply) = self.after_earlier_messages(&conn, &message, reply);
                let gw = Arc::downgrade(gateway);
                return Some(Box::pin(async move {
                    place.wait().await;
                    if kind == "chat.send"
                        && let Some(state) = state.upgrade()
                        && let Err((code, why)) =
                            Box::pin(ready_session(&state, &conn, workspace.as_deref(), &message))
                                .await
                    {
                        let extra = super::protocol::chat_send_echo(Some(&message));
                        reply(error_frame(code, &why, extra));
                        return Ok(());
                    }
                    if place.stopped() {
                        // As one dropped from the queue: its sender, then every
                        // client of the user.
                        let why = "Dropped by /stop before it ran";
                        let extra = super::protocol::chat_send_echo(Some(&message));
                        reply(error_frame("CHAT_CANCELLED", why, extra));
                        if let Some(gw) = gw.upgrade() {
                            let session = message["sessionId"].as_str().unwrap_or_default();
                            let mut payload = json!({"error": why, "cancelled": true});
                            if let Some(turn) = message.get("turnId") {
                                payload["turnId"] = turn.clone();
                            }
                            Self::publish(&gw, "chat.error", &conn.user_id, session, payload);
                        }
                        return Ok(());
                    }
                    if kind == "chat.interject" {
                        let session = message["sessionId"].as_str().unwrap_or_default();
                        let text = message["content"].as_str().unwrap_or_default();
                        if message["aside"] == true {
                            chat.chat_aside(conn, session.into(), text.into(), reply)
                                .await;
                        } else {
                            chat.chat_interject(conn, session.into(), text.into(), reply)
                                .await;
                        }
                    } else {
                        // `handleChatSteer` is a text-only send with the mode.
                        let mut send = ChatSend::from_frame(&message);
                        send.workspace_id = workspace;
                        if kind == "chat.steer" {
                            send.turn_id = None;
                            send.has_files = false;
                            send.file_refs.clear();
                            send.replaces = None;
                        }
                        chat.chat_send(conn, send, reply).await;
                    }
                    Ok(())
                }));
            }
            "chat.queue.list" | "chat.queue.edit" | "chat.queue.cancel" | "chat.queue.reorder"
            | "chat.queue.promote" | "chat.steer.restart"
                if self.chat.get().is_some() =>
            {
                let chat = Arc::clone(self.chat.get()?);
                let conn = Self::chat_connection(context);
                let reply = Self::reply_to(gateway, connection_id);
                return Some(Box::pin(async move {
                    chat.chat_queue(conn, message, reply).await;
                    Ok(())
                }));
            }
            "session.stop" | "replay" | "permission.respond" | "approval.respond" | "voice.set"
            | "remote.frame" | "command" => {}
            "doc.join" | "doc.update" | "doc.awareness" | "doc.leave" if self.docs_enabled => {}
            _ => {
                no_handler(gateway, connection_id, &kind);
                return None;
            }
        }
        // The rest awaits the database; they run off the socket loop.
        let me = self.me.upgrade()?;
        let gw = Arc::clone(gateway);
        let id = connection_id.to_owned();
        let ctx = context.clone();
        // Taken now, in frame order: the frame's place in the voice chain.
        let voice_turn = (kind == "voice.set").then(|| {
            let (done, next) = tokio::sync::oneshot::channel::<()>();
            (lock(&self.voice_tail).replace(next), done)
        });
        let doc_turn = kind.starts_with("doc.").then(|| {
            let (done, next) = tokio::sync::oneshot::channel::<()>();
            (
                lock(&self.doc_tails).insert(connection_id.to_owned(), next),
                done,
            )
        });
        Some(Box::pin(async move {
            let out = match kind.as_str() {
                "session.stop" => {
                    let session = message["sessionId"].as_str().unwrap_or_default();
                    me.session_stop(&gw, &id, &ctx, session).await
                }
                "replay" => me.replay(&gw, &id, &ctx, &message).await,
                "permission.respond" => {
                    me.permission_respond(&gw, &id, &ctx, &message).await;
                    Ok(())
                }
                "approval.respond" => {
                    let state = me.state.upgrade().ok_or("front shut down")?;
                    approval_respond(&state, &gw, &id, &ctx.user_id, &message).await;
                    Ok(())
                }
                "voice.set" => {
                    let (before, done) = voice_turn.unzip();
                    if let Some(Some(before)) = before {
                        // Err: the earlier frame was dropped; go on.
                        let _ = before.await;
                    }
                    let out = me.voice_set(&gw, &id, &ctx, &message).await;
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                    out
                }
                "remote.frame" => me.remote_frame(&id, &ctx, &message).await,
                "command" => me.command(&gw, &id, &ctx, &message).await,
                _ if doc_turn.is_some() => {
                    let (before, done) = doc_turn.unzip();
                    if let Some(Some(before)) = before {
                        // Err: the earlier frame's task was dropped; go on.
                        let _ = before.await;
                    }
                    let out = me.doc_frame(&gw, &id, &ctx, &message).await;
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                    out
                }
                _ => Ok(()),
            };
            if let Err(e) = &out {
                let code = match kind.as_str() {
                    "session.stop" => "SESSION_STOP_ERROR",
                    "voice.set" => "VOICE_ERROR",
                    _ => "INTERNAL_ERROR",
                };
                tracing::error!(err = %e, connection_id = %id, kind, "gateway handler failed");
                gw.send_to_connection(&id, &error_frame(code, e, Map::new()));
            }
            Ok(())
        }))
    }
}

/// `readPendingSnapshot`: the user's open permission requests and root-agent
/// approvals, in the shape `permission.pending` carries them.
fn pending_snapshot(state: Weak<AppState>) -> PendingSnapshotProvider {
    Arc::new(move |user: String| {
        let state = state.clone();
        Box::pin(async move {
            let state = state.upgrade().ok_or("front shut down")?;
            let db = state.db().map_err(|e| e.to_string())?.clone();
            let rows = PermissionManager::new(db.clone())
                .pending_requests(&user)
                .await
                .map_err(|e| e.to_string())?;
            let mut requests: Vec<_> = rows.iter().map(pending_request).collect();
            let mut approvals: Vec<_> = state
                .approvals
                .pending(Some(&user))
                .into_iter()
                .map(|p| p.public(crate::approvals::Audience::Snapshot))
                .collect();
            name_workspaces(&db, &user, &mut requests).await;
            name_workspaces(&db, &user, &mut approvals).await;
            Ok(json!({ "requests": requests, "approvals": approvals }))
        })
    })
}

/// One `PendingPermission`: `toolName`/`args` only when the row has them.
fn pending_request(r: &octipus_agent::permissions::PendingRequest) -> Value {
    let mut v = json!({"requestId": r.id, "toolId": r.tool_id, "action": r.action});
    for (key, from) in [("toolName", "toolName"), ("args", "toolArguments")] {
        if let Some(x) = r.context.get(from).filter(|x| !x.is_null()) {
            v[key] = octipus_models::js::shown(x);
        }
    }
    if let Some(s) = &r.session_id {
        v["sessionId"] = json!(s);
    }
    v
}

/// `wireMessageHandler`: install the dispatcher, the pending snapshot and
/// the close hook on `gw`.
pub(crate) fn install(state: &Arc<AppState>, gw: &Arc<Gateway>, db: PgPool) -> Arc<Dispatcher> {
    // The agent host takes its manager, permission manager and turn queue from here.
    let agents = AgentManager::new(MAX_AGENTS);
    let permissions = PermissionManager::new(db);
    bridge_permissions(&permissions, gw.hub(), Some(&agents));
    crate::routes::channels::permission_prompts::listen(state, &permissions);
    let dispatcher = Dispatcher::new(state, agents, permissions, SessionTurns::default());
    let _ = dispatcher.gateway.set(Arc::downgrade(gw));
    if dispatcher.docs_enabled {
        maintain_docs(Arc::downgrade(&dispatcher));
    }
    gw.set_message_handler(Arc::clone(&dispatcher) as Arc<dyn MessageHandler>);
    gw.set_pending_snapshot_provider(pending_snapshot(Arc::downgrade(state)));
    let weak = Arc::downgrade(&dispatcher);
    let gw_weak = Arc::downgrade(gw);
    gw.set_connection_closed_handler(Arc::new(move |ctx: &ConnectionContext| {
        if let (Some(d), Some(gw)) = (weak.upgrade(), gw_weak.upgrade()) {
            d.connection_closed(&gw, ctx);
        }
    }));
    dispatcher
}

/// Service the live documents' deadlines for as long as the dispatcher
/// lives (Node's per-document timers).
fn maintain_docs(dispatcher: Weak<Dispatcher>) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    rt.spawn(async move {
        let mut tick = tokio::time::interval(DOC_MAINTAIN_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(docs) = dispatcher.upgrade().map(|d| d.built_docs()) else {
                return;
            };
            if let Some(docs) = docs
                && let Err(err) = docs.maintain().await
            {
                tracing::error!(%err, "Live document maintenance failed");
            }
        }
    });
}

/// The close hook: rooms and spaces the connection was in show it gone
/// (`presenceAfterClose`), and its voice session leaves voice mode unless
/// another connection of the user holds it; its live documents let it go;
/// what it opened on other installs closes (`remoteConnectionClosed`).
impl Dispatcher {
    fn connection_closed(&self, gw: &Arc<Gateway>, ctx: &ConnectionContext) {
        if let Some(state) = self.state.upgrade()
            && let Some(visitor) = state.federation_visitor.get()
        {
            visitor.connection_closed(&ctx.connection_id);
        }
        if let Some(session) = &ctx.voice_session_id {
            // Same lock as `voice_set`: no activation slips in between the
            // check and the removal.
            let mut voice = lock(&self.voice);
            if !voice_held_elsewhere(gw, &ctx.user_id, &ctx.connection_id, session) {
                voice.remove(&voice_key(session, &ctx.user_id));
            }
        }
        // Its open documents lose the connection (`connectionClosed`), after
        // its queued `doc.*` frames: a join still in flight would otherwise
        // register the closed connection as a peer after the cleanup.
        let tail = lock(&self.doc_tails).remove(&ctx.connection_id);
        lock(&self.chat_tails).remove(&ctx.connection_id);
        if self.docs_enabled {
            let me = self.me.clone();
            let conn = ctx.connection_id.clone();
            tokio::spawn(async move {
                if let Some(tail) = tail {
                    // Err: the last frame's task was dropped; it is done too.
                    let _ = tail.await;
                }
                let Some(docs) = me.upgrade().and_then(|d| d.built_docs()) else {
                    return;
                };
                if let Err(err) = docs.connection_closed(&conn).await {
                    tracing::error!(%err, connection_id = conn, "Closing a connection's live documents failed");
                }
            });
        }
        let resources: Vec<String> = ctx
            .resources
            .iter()
            .filter(|r| r.starts_with("room:") || r.starts_with("space:"))
            .cloned()
            .collect();
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if resources.is_empty() {
            return;
        }
        tokio::spawn(async move {
            let Ok(sp) = crate::routes::spaces::Sp::new(&state).await else {
                return;
            };
            for r in resources {
                let out = if let Some(room) = r.strip_prefix("room:") {
                    crate::routes::rooms::publish_room_presence(&sp, room).await
                } else {
                    let space = r.strip_prefix("space:").unwrap_or_default();
                    crate::routes::rooms::publish_space_presence(&sp, space).await
                };
                if out.is_err() {
                    tracing::error!(resource = %r, "presence publish after close failed");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_match_node_regex() {
        for (s, want) in [
            ("@octipus hi", true),
            ("hey @Octipus.", true),
            ("x@octipus", false),
            ("@@octipus", false),
            ("@octipusx", false),
            ("@octipus_", false),
            ("@octipus@x", false),
            ("(@OCTIPUS)", true),
            ("@octipu", false),
            ("", false),
        ] {
            assert_eq!(mentions_octipus(s), want, "{s}");
        }
    }

    #[test]
    fn scoped_tokens_may_not_drive_the_agent() {
        let read = vec!["api:read".to_owned()];
        let err = Some("API token missing required scope \"api:chat\"".to_owned());
        assert_eq!(frame_scope_error(&[], &json!({"type": "chat.send"})), None);
        assert_eq!(
            frame_scope_error(&["api:admin".into()], &json!({"type": "command"})),
            None
        );
        for t in CHAT_FRAMES {
            assert_eq!(frame_scope_error(&read, &json!({"type": t})), err, "{t}");
        }
        for (m, want) in [
            (json!({"type": "room.post", "content": "hi"}), None),
            (
                json!({"type": "room.post", "content": "hi", "addressed": true}),
                err.clone(),
            ),
            (
                json!({"type": "room.post", "content": "/help", "addressed": true}),
                None,
            ),
            (
                json!({"type": "room.post", "content": "@octipus go"}),
                err.clone(),
            ),
            (
                json!({"type": "room.post", "content": "/x", "inlineUi": {}}),
                err.clone(),
            ),
            (json!({"type": "room.subscribe", "roomId": "r"}), None),
            (json!({"type": "doc.join"}), None),
            (
                json!({"type": "remote.frame", "frame": {"type": "room.post", "content": "@octipus"}}),
                err.clone(),
            ),
            (
                json!({"type": "remote.frame", "frame": {"type": "chat.send"}}),
                None,
            ),
            // The carried frame is passthrough in zod: Node asks only when
            // `content` is a string, or `inlineUi` is neither null nor absent.
            (
                json!({"type": "remote.frame", "frame": {"type": "room.post", "content": 1, "addressed": true}}),
                None,
            ),
            (
                json!({"type": "remote.frame", "frame": {"type": "room.post", "addressed": true}}),
                None,
            ),
            (
                json!({"type": "remote.frame", "frame": {"type": "room.post", "content": "hi", "inlineUi": null}}),
                None,
            ),
            (
                json!({"type": "remote.frame", "frame": {"type": "room.post", "content": 1, "inlineUi": {}}}),
                err.clone(),
            ),
        ] {
            assert_eq!(frame_scope_error(&read, &m), want, "{m}");
        }
    }

    #[test]
    fn pending_requests_omit_missing_tool_fields() {
        let row =
            |context: Value, session: Option<&str>| octipus_agent::permissions::PendingRequest {
                id: "r".into(),
                agent_id: "a".into(),
                session_id: session.map(str::to_owned),
                tool_id: "t".into(),
                action: "x".into(),
                context,
                created_at: chrono::DateTime::default(),
            };
        assert_eq!(
            pending_request(&row(json!({}), None)),
            json!({"requestId": "r", "toolId": "t", "action": "x"})
        );
        assert_eq!(
            pending_request(&row(
                json!({"toolName": "shell", "toolArguments": {"c": 1}}),
                Some("s")
            )),
            json!({"requestId": "r", "toolId": "t", "action": "x", "toolName": "shell",
                   "args": {"c": 1}, "sessionId": "s"})
        );
        // A browser would round this number, so it goes out as text.
        let asked = json!({"toolArguments": {"id": 9_007_199_254_740_993_i64}});
        assert_eq!(
            pending_request(&row(asked, None))["args"],
            json!({"id": "9007199254740993"})
        );
    }
}
