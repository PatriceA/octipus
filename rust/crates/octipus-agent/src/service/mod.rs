//! The agent service: what a chat message becomes (`AgentService.handleMessage`
//! in `src/core/agent/service.ts`) and the gateway's chat entry points
//! (`handleChatSend`, `handleChatSteer`, `handleChatInterject` and
//! `publishSessionStats` in `src/core/gateway/message-handler.ts`).
//!
//! A `chat.send` steers the session's running root agent when it can, else
//! it is answered `chat.delivery` (`queued`, `restarted`, `refused`) and runs
//! as its own turn behind the session's earlier ones ([`SessionTurns`]). The
//! turn checks the session, the token budget and the input guard, classifies
//! the message ([`classify_message`]), runs the root agent
//! ([`RootTurnRunner::spawn_admitted`] / [`RootTurnRunner::run_spawned`]),
//! guards the answer, adds the `_Sources: …_` footer, stores the rows and is
//! published as `chat.response` (source `rootAgent`) and `session.stats`. A
//! message sent in place of an earlier one (`replaces`) stops the running turn
//! and takes that message and what followed it out of the chat first. A
//! side question (`chat.interject`) is answered beside the running turn.
//!
//! Dark: nothing routes here until the gateway cutover (item c9764a53). The
//! root agent's prompt and tools come from a [`RootAgentFactory`]; what Node
//! composes around the turn (memory, context hooks, plugins, spaces, rooms,
//! commands, plan execution, the voice gate) is listed in the item handoff
//! `docs/handoffs/b04ea41d.md`.

mod branch;
pub mod commands;
pub mod compose;
pub mod followups;
mod replace;
mod store;
mod turns;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use octipus_models::{Message, Request};
use serde_json::{Map, Value, json};
use tokio::time::{Duration, Instant};
use tracing::Instrument as _;

pub use branch::{BranchError, SUFFIX as BRANCH_SUFFIX, branch};
pub use compose::{
    ComposeInput, ComposedRoot, ComposingFactory, EMAIL_TOOLS, RootModel, ToolExecutor, TurnSetup,
    compose_root, default_persona_block, default_persona_fields, executed_tools,
};
pub use followups::{FollowupStore, MemFollowups, PgFollowups};
pub use replace::Replaced;
pub use store::{
    ChatStore, MessageCursor, NewMessage, PgChatStore, SessionRow, SessionStats, StoreError,
    UsageContext, began_without_instructions, generation_of, tool_sink, usage_metadata,
};
pub use turns::{SessionTurns, TurnCancelled, TurnKind, TurnOptions, TurnReservation};

use crate::agent_manager::{AgentStatus, SpawnRefused};
use crate::classifier::{Classification, classify_message, js_number};
use crate::guards::{
    GuardAction, block_response, guard_input, guard_output, strip_swarm_scaffolding,
};
use crate::hub::NewEvent;
use crate::model::ChatModel;
use crate::persistence::{AmbientOrigin, resolve_agent_origin};
use crate::root_turn::{
    RootTurn, RootTurnRunner, StopOnDrop, TurnEvent, TurnEventKind, TurnExtras, TurnOutcome,
    turn_event_to_gateway,
};
use crate::runner::Agent;
use crate::steering::Steering;
use crate::swarm::{LevelDefaults, NodeBudget};
use crate::trajectories::trace::{RunInfo, TraceHost};
use crate::trajectories::{self, RecorderOptions, TrajectoryRecorder};
use crate::turn_media::TurnMediaItem;

/// What a turn cleared while it ran answers.
pub const CLEARED_RESPONSE: &str = "Conversation was cleared while this turn was running.";

/// Titles a turn replaces with the message (`genericTitles`).
const GENERIC_TITLES: &[&str] = &[
    "new chat",
    "untitled",
    "webchat conversation",
    "telegram conversation",
    "api conversation",
    "slack conversation",
    "teams conversation",
];

/// Does the next turn name a chat with this title after its message?
fn is_generic_title(title: &str) -> bool {
    let title = title.trim().to_lowercase();
    title.is_empty() || GENERIC_TITLES.contains(&title.as_str()) || title.ends_with(" conversation")
}

/// The brief `/intake` left in `context.planningState`, when `message` is "go".
fn plan_to_run<'a>(context: &'a Value, message: &str) -> Option<&'a str> {
    static GO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(go|start|execute|run|do it|let'?s ?go)$")
            .unwrap_or_else(|_| unreachable!())
    });
    let plan = context.get("planningState")?;
    let brief = plan.get("brief")?.as_str().filter(|b| !b.is_empty())?;
    let open = plan.get("active") != Some(&Value::Bool(true))
        && plan.get("executed") != Some(&Value::Bool(true));
    (open && GO.is_match(crate::text::js_trim(message))).then_some(brief)
}

/// `isSessionControlMessage`: commands that reach a session at once.
#[must_use]
pub fn is_session_control_message(message: &str) -> bool {
    let t = crate::text::js_trim(message);
    let Some(rest) = t.strip_prefix('/') else {
        return false;
    };
    let lower = rest.to_ascii_lowercase();
    ["stop", "clear", "status", "cancel", "help"]
        .iter()
        .any(|c| {
            lower.strip_prefix(c).is_some_and(|after| {
                after.is_empty()
                    || after.starts_with(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
            })
        })
}

/// `appendSources`: the `_Sources: …_` footer.
#[must_use]
pub fn append_sources(content: &str, sources: &[String]) -> String {
    if sources.is_empty() {
        return content.to_owned();
    }
    format!("{content}\n\n_Sources: {}_", sources.join(", "))
}

/// `sessionTokenBudget`: an explicit `context.tokenBudget` (0 = unlimited)
/// or the install's cap.
#[must_use]
pub fn session_token_budget(context: &Value, default_budget: u64) -> (u64, bool) {
    match context.get("tokenBudget").and_then(Value::as_f64) {
        Some(v) if v.is_finite() && v >= 0.0 => {
            // ponytail: a budget beyond 2^53 tokens saturates.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let cap = v as u64;
            (cap, true)
        }
        _ => (default_budget, false),
    }
}

/// `Number.prototype.toLocaleString()` in `en-US` for an integer.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `sessionBudgetMessage`.
#[must_use]
pub fn session_budget_message(used: u64, cap: u64, explicit: bool) -> String {
    format!(
        "Session token budget exhausted ({} / {} tokens). This is the conversation's cumulative limit, separate from the daily cap. {}You can also start a new session; that does not reset daily usage.",
        grouped(used),
        grouped(cap),
        if explicit {
            "This session has an explicit tokenBudget override; raise it to continue here. "
        } else {
            "An admin can raise agent.maxTokenBudget in Settings → System → Advanced configuration → Agent (0 = unlimited). "
        }
    )
}

/// A root agent built for one turn.
pub struct RootAgent<M> {
    pub agent: Agent<M>,
    /// The model id (`swarm_nodes.model`, the agent's `model`).
    pub model: String,
    /// `model_config.name` of the row.
    pub model_name: Option<String>,
    /// The conversation's workspace chose the row.
    pub model_from_workspace: bool,
    /// The row's provider (`cost_log.metadata.provider`; prices the call).
    pub provider: String,
    /// The lite root prompt: the classifier topic is a routing hint there,
    /// so the footer names it (`classifier(<topic>)`).
    pub lite: bool,
    /// [`Attached::stored`].
    pub attachments: Vec<Value>,
    /// The composed prompt and tools ([`compose_root`]): the turn then stores
    /// `promptContext` / `promptComposition` with the user row, the session's
    /// `toolGroups` / `staticPrompt` and native conversation snapshot, the
    /// lane as the agent's topic and the prompt fill for `session.stats`.
    /// `None` (a test factory): none of those are written.
    pub composed: Option<ComposedRoot>,
    /// Awaited once the turn has ended well and its answer is stored.
    pub answered: Option<Answered>,
}

/// What a turn's setup leaves to do for when its prompt was answered. A turn
/// that failed, was stopped or was cleared does not get there.
pub type Answered = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// The files the person attached to a message, as the turn uses them.
#[derive(Debug, Clone, Default)]
pub struct Attached {
    /// The images shown to the model with the message.
    pub media: Vec<octipus_models::Media>,
    /// One entry per file (`{ type, path, filename, mimeType, size, source }`),
    /// stored with the message as `metadata.attachments`.
    pub stored: Vec<Value>,
}

/// What the factory builds a root agent from.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // independent facts of the turn
pub struct TurnPlan<'a> {
    pub session: &'a SessionRow,
    pub user_id: &'a str,
    pub message: &'a str,
    pub classification: &'a Classification,
    pub guard_flags: &'a [&'static str],
    /// `inline` or `file`, and whether the composer forced it.
    pub output_mode: &'static str,
    pub output_forced: bool,
    /// The reply is read aloud (the spoken-reply directive).
    pub spoken: bool,
    /// How the turn is to end its answer ([`MessageOptions::closing`]).
    pub closing: Option<&'a str>,
    /// The slot `send_status_update` writes (the empty-answer fallback).
    pub last_status: Arc<Mutex<Option<String>>>,
    /// The message's attached files ([`MessageOptions::attached_files`]).
    pub attached_files: &'a [Value],
    /// The transport that delivered the message.
    pub channel: Option<&'a str>,
    /// A shared channel's transcript, already bounded and fenced by its adapter.
    pub group_context: Option<&'a str>,
    /// A read-only hook turn (`security/read-only-turn.ts`): the factory
    /// marks the session for the turn's length.
    pub read_only: bool,
    /// An ASK of this turn is refused at once instead of waiting for an
    /// answer, unless the session's environment lets background work ask.
    pub unattended: bool,
    /// The `model_config.name` the caller asked for, over the session's
    /// `/model` and the lane's binding. The factory runs it or fails.
    pub model: Option<&'a str>,
    /// The saved generation of an unattended monitor continuation.
    pub monitor_generation: Option<&'a str>,
    /// `AgentTrigger` of the turn (`user`, `monitor`, `room`).
    pub trigger: &'static str,
    /// Companion's own turn, see [`MessageOptions::internal`].
    pub internal: &'a InternalTurn,
}

/// Builds the root agent of a turn: model selection, prompt composition and
/// tool registration (`runRootAgent` before the worker runs).
pub trait RootAgentFactory: Send + Sync {
    type Model: ChatModel + 'static;
    /// The root agent for `plan`.
    ///
    /// # Errors
    /// No agent can run (no model, …); the text is the turn's failure.
    fn build(
        &self,
        plan: &TurnPlan<'_>,
    ) -> impl std::future::Future<Output = Result<RootAgent<Self::Model>, String>> + Send;
}

/// Answers a side question (`answerSideQuestion` without its prefix).
pub trait SideQuestion: Send + Sync {
    /// The persona name the reply is prefixed with (`Octipus` by default).
    fn persona<'a>(&'a self, user_id: &'a str) -> BoxFuture<'a, String>;
    /// The reply text.
    ///
    /// # Errors
    /// The model call failed; the text is shown instead of a reply.
    fn answer<'a>(
        &'a self,
        session_id: &'a str,
        user_id: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>>;
    /// As [`SideQuestion::answer`], for `/btw`: nothing of the question or the
    /// reply is kept in the conversation.
    ///
    /// # Errors
    /// As [`SideQuestion::answer`].
    fn aside<'a>(
        &'a self,
        session_id: &'a str,
        user_id: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>>;
}

/// A [`SideQuestion`] answered by one tool-less completion on `model`.
pub struct ModelSideQuestion<M> {
    pub model: M,
    pub model_id: String,
    pub persona: String,
}

impl<M: ChatModel> SideQuestion for ModelSideQuestion<M> {
    fn persona<'a>(&'a self, _user_id: &'a str) -> BoxFuture<'a, String> {
        Box::pin(async move { self.persona.clone() })
    }

    fn answer<'a>(
        &'a self,
        session_id: &'a str,
        user_id: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let req = Request {
                model: self.model_id.clone(),
                messages: vec![
                    Message::system(format!(
                        "You are {}. Answer this side question briefly; the main task keeps running.",
                        self.persona
                    )),
                    Message::user(content),
                ],
                session_id: Some(session_id.to_owned()),
                user_id: Some(user_id.to_owned()),
                ..Request::default()
            };
            self.model
                .complete(&req)
                .await
                .map(|c| c.content)
                .map_err(|e| e.message)
        })
    }

    // It reads and writes no rows, so an aside is the same call.
    fn aside<'a>(
        &'a self,
        session_id: &'a str,
        user_id: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        self.answer(session_id, user_id, content)
    }
}

/// The service's settings.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// `agent.maxTokenBudget` (0 = unlimited).
    pub max_token_budget: u64,
    /// The root node's budget defaults.
    pub levels: LevelDefaults,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            max_token_budget: 10_000_000,
            levels: LevelDefaults::default(),
        }
    }
}

/// `TurnResult`: what a message was answered.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // independent facts of the answer
pub struct MessageResult {
    pub response: String,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub outcome: Option<TurnOutcome>,
    pub classification: Classification,
    pub latency_ms: Option<u64>,
    /// `metadata.limit`: the structured spend-budget / quota refusal.
    pub limit: Option<Value>,
    /// The concurrent-agent cap refused the spawn and nothing was stored.
    pub not_started: bool,
    /// Nothing of the turn was stored, not even what was asked: the chat's
    /// newest message is an earlier turn's, already learned from.
    pub unstored: bool,
    pub spoken: bool,
    /// The images and speech the turn made for the person.
    pub media: Vec<TurnMediaItem>,
    /// The MCP Apps the turn's tool calls came with.
    pub apps: Vec<Value>,
    /// An observation or briefing turn: never learned from.
    pub internal: bool,
    /// The stored row of the answer, which a client that has both shows once.
    pub message_id: Option<String>,
    /// The answer of a control command (`/status`, `/help`): it did not wait
    /// for the session's turn, and a running one goes on.
    pub control: bool,
}

impl MessageResult {
    fn plain(
        response: impl Into<String>,
        session_id: Option<&str>,
        classification: Classification,
    ) -> Self {
        Self {
            response: response.into(),
            session_id: session_id.map(str::to_owned),
            agent_id: None,
            outcome: None,
            classification,
            latency_ms: None,
            limit: None,
            not_started: false,
            unstored: false,
            spoken: false,
            media: Vec::new(),
            apps: Vec::new(),
            internal: false,
            message_id: None,
            control: false,
        }
    }

    fn refused_before_start(session_id: &str, why: &str) -> Self {
        let mut result = Self::plain(
            format!("Turn not started: {why}"),
            Some(session_id),
            Classification::fixed("casual", 0.0),
        )
        .failed();
        result.not_started = true;
        result
    }

    fn stored_as(mut self, id: Option<String>) -> Self {
        self.message_id = id;
        self
    }

    fn failed(mut self) -> Self {
        self.outcome = Some(TurnOutcome::Failed);
        self
    }

    /// The JSON Node sends (`chat.response` payload `response`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("response".into(), json!(self.response));
        if let Some(s) = &self.session_id {
            m.insert("sessionId".into(), json!(s));
        }
        if let Some(a) = &self.agent_id {
            m.insert("agentId".into(), json!(a));
        }
        if let Some(id) = &self.message_id {
            m.insert("messageId".into(), json!(id));
        }
        if let Some(o) = self.outcome {
            m.insert("outcome".into(), json!(o.as_str()));
        }
        m.insert("classification".into(), self.classification.to_json());
        let mut meta = Map::new();
        if let Some(l) = self.latency_ms {
            meta.insert("latencyMs".into(), json!(l));
        }
        if let Some(l) = &self.limit {
            meta.insert("limit".into(), l.clone());
        }
        if !meta.is_empty() {
            m.insert("metadata".into(), Value::Object(meta));
        }
        if !self.media.is_empty() {
            let media: Vec<Value> = self.media.iter().map(TurnMediaItem::live_json).collect();
            m.insert("media".into(), Value::Array(media));
        }
        if !self.apps.is_empty() {
            m.insert("apps".into(), Value::Array(self.apps.clone()));
        }
        if self.not_started {
            m.insert("notStarted".into(), json!(true));
        }
        if self.spoken {
            m.insert("spoken".into(), json!(true));
        }
        Value::Object(m)
    }
}

/// Words someone else left through a guest link, which the chat's owner sends:
/// the turn is the owner's, the words are not. Their stored row says so
/// (`trigger: "guest"`), so nothing that reads the owner's own words takes them.
#[derive(Debug, Clone)]
pub struct GuestWords {
    /// The waiting message they were.
    pub message_id: String,
    /// The name the guest gave.
    pub name: String,
}

/// How a message enters a turn (`handleMessage`'s optional arguments).
#[derive(Debug, Default)]
pub struct MessageOptions {
    pub channel: Option<String>,
    /// The composer's per-message `inline` / `file` override.
    pub forced_output_mode: Option<&'static str>,
    /// The reply is read aloud.
    pub spoken: bool,
    /// How the turn is to end its answer. It goes to the turn's prompt, not
    /// to the message, which routes the turn and is kept in the session.
    pub closing: Option<String>,
    /// A place in the session's queue the caller took (a `restart` send).
    pub reservation: Option<TurnReservation>,
    /// The workspace files attached to the message (`AttachedFileRef[]`:
    /// `path`, optional `version` and `protectionLevel`).
    pub attached_files: Vec<Value>,
    /// A public group turn reads only the supplied shared context.
    pub group_context: Option<String>,
    /// The turn may only read (a `readOnly` hook): see [`TurnPlan::read_only`].
    pub read_only: bool,
    /// Nobody who could answer a permission question follows this turn (a
    /// hook, a program's one-shot call): see [`TurnPlan::unattended`].
    pub unattended: bool,
    /// The model this turn's root agent must run on: see [`TurnPlan::model`].
    pub model: Option<String>,
    /// Companion's own background turns (`handleMessage`'s `internal`).
    pub internal: InternalTurn,
    /// The user's earlier message this one takes the place of: it and
    /// everything after it leave the conversation once the turn is admitted.
    pub replaces: Option<String>,
    /// The client's id for this turn: with it, `chat.sent` tells the client
    /// which stored row its message became.
    pub turn_id: Option<String>,
    /// What becomes of the person's steers the turn does not read (S8).
    pub unread_steers: UnreadSteers,
    /// The workspace the message was sent from: a command in a chat without
    /// a workspace works there.
    pub workspace_id: Option<String>,
    /// When the person sent the message, which may be long before its turn
    /// runs; `None`: now. Companion's conversation records it.
    pub sent_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The message is a guest's ([`GuestWords`]). It is never a command, nor
    /// the next answer of one the owner is in.
    pub guest: Option<GuestWords>,
}

/// The chat reply behind a message handed to Companion: the session whose
/// notification it answers, and where it was written.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReplyOrigin {
    pub session: String,
    pub channel: String,
    pub chat: String,
    /// The thread the answer goes into (Slack, Mattermost).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
}

/// Runs after the turn's admission and before it starts; an `Err` ends the
/// turn unstarted (`handleMessage`'s `beforeStart`).
pub type BeforeStart = Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// A resource that exists only while this turn owns the session queue. It is
/// taken at the head of the queue, from what holds then.
pub type BeginAttendance = Arc<dyn Fn() -> BoxFuture<'static, Box<dyn Send>> + Send + Sync>;

/// A read-only session briefing: the model it runs on (`settings.modelName`,
/// never a topic lane) and its token budget (`settings.turnTokenBudget`).
#[derive(Debug, Clone)]
pub struct Briefing {
    pub model: String,
    pub budget: u64,
}

/// `handleMessage`'s `internal`: what marks a turn as Companion's own. Such a
/// turn is never `user`-triggered and its rows stay out of the chat.
#[derive(Clone, Default)]
pub struct InternalTurn {
    /// `companionObservation`: a supervisor check-in; its rows are private.
    pub observation: bool,
    /// `companionBriefing*`: a read-only briefing turn; its rows are private.
    pub briefing: Option<Briefing>,
    /// The settings revision the turn was claimed under; a supervisor tool
    /// call under another one is refused as stale. `None`: read at turn start.
    pub authority_revision: Option<i64>,
    /// The turn's token cap (`companionTokenCap`); a briefing also keeps to
    /// its own budget. `None`: the supervisor's `turnTokenBudget`.
    pub token_budget: Option<u64>,
    /// `beforeStart`: the last authority check, after admission.
    pub before_start: Option<BeforeStart>,
    /// Runs where `before_start` does, for a turn that stays its owner's: it
    /// readies the session at the head of its queue.
    pub prepare: Option<BeforeStart>,
    /// Hold a channel's approval destination until this turn releases the queue.
    pub attendance: Option<BeginAttendance>,
    /// An owner-initiated Companion delegation may put a question to the
    /// owner. It remains a monitor turn for all execution permissions.
    pub companion_question: bool,
    /// The schedule the turn runs for; its agent keeps it in `origin`.
    pub hook_id: Option<String>,
    /// Set on the owner's chat reply that Companion takes for another session.
    pub reply_to: Option<ReplyOrigin>,
}

impl std::fmt::Debug for InternalTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InternalTurn")
            .field("observation", &self.observation)
            .field("briefing", &self.briefing)
            .field("authority_revision", &self.authority_revision)
            .field("token_budget", &self.token_budget)
            .field("before_start", &self.before_start.is_some())
            .field("prepare", &self.prepare.is_some())
            .field("attendance", &self.attendance.is_some())
            .field("companion_question", &self.companion_question)
            .field("hook_id", &self.hook_id)
            .field("reply_to", &self.reply_to)
            .finish()
    }
}

impl InternalTurn {
    /// Its rows are internal (`withMessageVisibility`).
    #[must_use]
    pub fn hidden(&self) -> bool {
        self.observation || self.briefing.is_some()
    }
}

/// `SteerAttempt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerAttempt {
    pub steered: bool,
    /// A root turn runs all the same (the message would wait for it).
    pub running: bool,
    /// Why it was not steered; on a steered message, that the turn ended
    /// right after taking it, so nobody knows whether the model used it.
    pub reason: Option<String>,
    /// The steering ticket of a steered message, for its label.
    pub ticket: Option<u64>,
    /// The stored row of a steered message: a client drops it by this id
    /// when the steer goes back into the queue (`chat.steering` `returned`).
    pub message_id: Option<String>,
}

/// A steer that finds its owner's turn reserved but not yet running.
const STILL_STARTING: &str = "The running turn is still starting and cannot take messages yet.";
/// A message kept for its owner's starting turn (S5 point 5).
const PARKED: &str = "The turn is still starting: your message joins it once it runs.";

/// A message parked for the owner's starting turn `turn`, after `stops`
/// `/stop`s; `token` is its place in the order.
#[derive(Clone, Copy)]
struct ParkedWait {
    turn: u64,
    stops: u64,
    token: u64,
}

/// How long a parked message waits for its turn's root at most.
const PARK_LONGEST: Duration = Duration::from_mins(2);
const PARKED_BEHIND: &str =
    "Your earlier messages join the running turn first; this one joins after them.";

const STEER_UNCONFIRMED: &str = "The turn ended just as it took this message; it may not have been acted on. Send it again if you miss an answer.";

impl SteerAttempt {
    /// Not steered, for `reason`.
    #[must_use]
    pub fn no(running: bool, reason: &str) -> Self {
        Self {
            steered: false,
            running,
            reason: Some(reason.to_owned()),
            ticket: None,
            message_id: None,
        }
    }
}

/// Give `content` to a run that was running a moment ago. When it has `ended`
/// since: unread, the message is a normal turn's; read, it is never sent a
/// second time, as it may have had effects.
fn hand_over(steering: &Steering, message: Message, ended: impl FnOnce() -> bool) -> SteerAttempt {
    let Some(ticket) = steering.steer(message) else {
        return SteerAttempt::no(true, "The running turn is already finishing.");
    };
    let ended = ended();
    if ended && steering.take_back(ticket) {
        return SteerAttempt::no(false, "The running turn ended before the message arrived.");
    }
    SteerAttempt {
        steered: true,
        running: !ended,
        reason: ended.then(|| STEER_UNCONFIRMED.to_owned()),
        ticket: Some(ticket),
        message_id: None,
    }
}

/// Who a steer is from, for its label (S8): an unread one is queued again
/// with these.
#[derive(Debug, Clone, Copy, Default)]
struct SteerFrom<'a> {
    turn_id: Option<&'a str>,
    source: &'a str,
    /// When it was first sent; `None`: when its row is stored.
    sent_at: Option<chrono::DateTime<chrono::Utc>>,
    spoken: bool,
    output_mode: Option<&'a str>,
    workspace_id: Option<&'a str>,
    /// An unread steer goes back into the queue (S8): only for senders on
    /// the chat socket, who get the answer of the queued copy.
    requeue: bool,
    notify: bool,
    /// The send's `fileRefs` (S4 step 5): steered only into an agent that
    /// takes them mid-turn ([`Steering::files`]).
    files: &'a [Value],
}

/// The connection a chat frame came on (`ConnectionContext`).
#[derive(Debug, Clone)]
pub struct ChatConnection {
    pub connection_id: String,
    pub user_id: String,
    /// `webchat`, `tui`, …
    pub client_type: String,
}

/// A `chat.send` (or `chat.steer`) frame, as the protocol accepted it.
#[derive(Debug, Clone, Default)]
pub struct ChatSend {
    pub session_id: String,
    pub content: String,
    /// `auto` (default), `steer` or `restart`.
    pub mode: Option<String>,
    pub turn_id: Option<String>,
    pub spoken: bool,
    pub output_mode: Option<String>,
    /// The frame carries attachments or file references (never steered).
    pub has_files: bool,
    /// The session files the message carries (`fileRefs`).
    pub file_refs: Vec<Value>,
    /// The user's earlier message this one takes the place of.
    pub replaces: Option<String>,
    /// The connection's workspace, set by the server: a frame names none.
    pub workspace_id: Option<String>,
    /// Tell the user's phones when its turn ended.
    pub notify: bool,
}

impl ChatSend {
    /// From a parsed `chat.send` / `chat.steer` frame.
    #[must_use]
    pub fn from_frame(frame: &Value) -> Self {
        let s = |k: &str| frame.get(k).and_then(Value::as_str).map(str::to_owned);
        let has = |k: &str| {
            frame
                .get(k)
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        };
        Self {
            session_id: s("sessionId").unwrap_or_default(),
            content: s("content").unwrap_or_default(),
            mode: s("mode"),
            turn_id: s("turnId"),
            spoken: frame.get("spoken").and_then(Value::as_bool) == Some(true),
            output_mode: s("outputMode"),
            has_files: has("attachments") || has("fileRefs"),
            file_refs: frame
                .get("fileRefs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            replaces: s("replaces"),
            workspace_id: None,
            notify: frame.get("notify").and_then(Value::as_bool) == Some(true),
        }
    }
}

/// Interjects per session per window (`INTERJECT_MAX`, `INTERJECT_WINDOW_MS`).
const INTERJECT_MAX: usize = 5;
const INTERJECT_WINDOW: Duration = Duration::from_secs(10);

/// The agent service of one process.
pub struct AgentService<F> {
    pub runner: RootTurnRunner,
    pub turns: SessionTurns,
    store: Arc<dyn ChatStore>,
    factory: F,
    side: Option<Arc<dyn SideQuestion>>,
    /// Runs the slash commands `commands::answer` does not own.
    commands: Option<Arc<dyn commands::CommandPort>>,
    /// The between-turn checkpoint pass (`maybeCompactSession`).
    compactor: Option<Arc<crate::session_compaction::SessionCompactor>>,
    config: ServiceConfig,
    session_budget_default: Option<SessionBudgetDefault>,
    interjects: Mutex<HashMap<String, Vec<Instant>>>,
    /// `recordContextFill`: the last composed prompt's tokens and the model's
    /// window per session, for `session.stats`.
    context_fills: Mutex<HashMap<String, (u64, Option<u64>)>>,
    /// Where root turns are recorded (`TrajectoryRecorder`); `None`: not.
    trajectories: Option<TrajectorySink>,
    /// Which recorded turns also get a full trace; `None`: none.
    traces: Option<TraceHost>,
    /// Told each finished turn's session and result (`closeContextTurn`).
    finished: Option<TurnFinished>,
    /// Told the end of a turn whose message asked for it (`notify`).
    notify: Option<TurnNotify>,
    /// Where queued messages are kept (S5); `None`: in memory only.
    followups: Option<Arc<dyn FollowupStore>>,
    /// Woken when a queued message's edit ends, so a held queue moves on.
    queue_changed: Arc<tokio::sync::Notify>,
    /// Per (session, owner): the last kept position and the `/stop` fence.
    queue_marks: Arc<Mutex<HashMap<(String, String), QueueMarks>>>,
    /// Held while rows are put back (S8) or a `/stop` cancels: positions
    /// move only between, never under a cancel.
    queue_edits: Arc<tokio::sync::Mutex<()>>,
    /// Per (session, owner), held from reading the kept messages until they
    /// are told, so an older list never comes after a newer one.
    queue_told: Mutex<ChatLocks>,
    /// Root agents stopped by a Stop & send (S4 step 4): their unread steers
    /// go back to the queue although the run was stopped.
    send_stops: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Per (session, owner): rows parked for the starting turn, in the order
    /// they were sent (S5 point 5). They join it in that order.
    parked: ParkedRows,
}

/// Per (session, owner): the parked messages, by token, in order.
type ParkedRows = Arc<Mutex<HashMap<(String, String), Vec<u64>>>>;

/// A parked message's place in `parked`, given up when its wait ends.
struct ParkedRow {
    parked: ParkedRows,
    key: (String, String),
    token: u64,
}

impl Drop for ParkedRow {
    fn drop(&mut self) {
        let mut parked = self.parked.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(rows) = parked.get_mut(&self.key) {
            rows.retain(|t| *t != self.token);
            if rows.is_empty() {
                parked.remove(&self.key);
            }
        }
    }
}

/// A promotion under way (`promoting`): ended when dropped, also on a
/// cancelled or failed one, so no place waits for it for ever.
struct PromotingMark {
    marks: Arc<Mutex<HashMap<(String, String), QueueMarks>>>,
    changed: Arc<tokio::sync::Notify>,
    key: (String, String),
    /// Wake the waiting places: something may have changed.
    notify: bool,
}

impl Drop for PromotingMark {
    fn drop(&mut self) {
        if let Some(m) = self
            .marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&self.key)
        {
            m.promoting = m.promoting.saturating_sub(1);
        }
        if self.notify {
            self.changed.notify_waiters();
        }
    }
}

/// How the wait of a parked message ended.
#[derive(Debug, PartialEq, Eq)]
enum Waited {
    /// The owner's root of that turn runs and it is the first parked.
    Runs,
    /// A `/stop` of the owner came since it was parked.
    Stopped,
    /// The turn's root ended, another turn runs, or it took too long.
    Gone,
}

/// What becomes of the steers a turn did not read (steering v2, S8).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UnreadSteers {
    /// They are left as they are: in the conversation, with the runner's
    /// note, if any. A turn whose caller runs no kept messages.
    #[default]
    Left,
    /// They go back into the queue (when there is one) and run as their own
    /// messages, which the caller runs after the turn
    /// ([`AgentService::take_untasked`], [`AgentService::run_put_back`]).
    Requeued,
}

/// A lock per (session, owner).
type ChatLocks = HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>;

/// Where an owner's kept messages of a session stand in this process.
#[derive(Debug, Default, Clone, Copy)]
struct QueueMarks {
    /// The highest position kept so far.
    added: i64,
    /// Rows up to here were dropped by `/stop` and are being cancelled:
    /// no turn claims them.
    fence: i64,
    /// Unread steers put back in the queue (S8) that no task runs yet: the
    /// owner's `run_followup` runs that many more once its turn is over.
    untasked: usize,
    /// `/stop`s so far: a put-back after one is dropped like the queue.
    stops: u64,
    /// Rows claimed by a promotion that has not settled: a place that finds
    /// nothing waits for them, as one may come back unsteered.
    promoting: usize,
}

/// What [`AgentService::with_finished`] is told: the session and the result.
pub type TurnFinished = Arc<dyn Fn(&str, &MessageResult) + Send + Sync>;

/// What [`AgentService::with_notify`] is told: the user, the session and how
/// the turn ended.
pub type TurnNotify = Arc<dyn Fn(&str, &str, &Result<MessageResult, TurnCancelled>) + Send + Sync>;

/// Read the installation's current cumulative chat limit before starting a turn.
type SessionBudgetDefault = Arc<dyn Fn() -> BoxFuture<'static, u64> + Send + Sync>;

/// The trajectory recorder's database and workspace root.
#[derive(Clone)]
pub struct TrajectorySink {
    pub db: sqlx::PgPool,
    /// The install's absolute workspace root (`workspace.rootPath`), read
    /// when a turn starts.
    pub root: Arc<dyn Fn() -> BoxFuture<'static, std::path::PathBuf> + Send + Sync>,
    /// Hides the vault values the user could see.
    pub mask: trajectories::MaskHost,
}

/// Sessions whose prompt fill is kept (`MAX_TRACKED_SESSIONS`).
const MAX_TRACKED_FILLS: usize = 200;

/// Why `run_turn` did not get to an answer the normal way.
enum TurnError {
    /// Thrown before the turn could run (`turnFailed`'s error).
    Failed(String),
    /// The spawn was refused.
    Refused(SpawnRefused),
}

impl TurnError {
    /// The thrown error's `message` (the trajectory's `failureReason`).
    fn message(&self) -> String {
        match self {
            Self::Failed(e) => e.clone(),
            Self::Refused(r) => r.to_string(),
        }
    }
}

impl<F: RootAgentFactory> AgentService<F> {
    #[must_use]
    pub fn new(runner: RootTurnRunner, store: Arc<dyn ChatStore>, factory: F) -> Self {
        Self {
            runner,
            turns: SessionTurns::default(),
            store,
            factory,
            side: None,
            commands: None,
            compactor: None,
            config: ServiceConfig::default(),
            session_budget_default: None,
            interjects: Mutex::default(),
            context_fills: Mutex::default(),
            trajectories: None,
            traces: None,
            finished: None,
            notify: None,
            followups: None,
            queue_changed: Arc::new(tokio::sync::Notify::new()),
            queue_marks: Arc::default(),
            queue_edits: Arc::default(),
            queue_told: Mutex::default(),
            send_stops: Arc::default(),
            parked: Arc::default(),
        }
    }

    /// Keep queued messages in `store`, so a restart neither loses nor
    /// repeats them, and they can be edited, cancelled, moved or promoted.
    #[must_use]
    pub fn with_followups(mut self, store: Arc<dyn FollowupStore>) -> Self {
        self.followups = Some(store);
        self
    }

    /// Tell `notify` how the turn of a `chat.send` with `notify` ended.
    #[must_use]
    pub fn with_notify(mut self, notify: TurnNotify) -> Self {
        self.notify = Some(notify);
        self
    }

    /// Tell `finished` every turn's result once it is known, however the
    /// turn ended (the context-hook record is closed then).
    #[must_use]
    pub fn with_finished(mut self, finished: TurnFinished) -> Self {
        self.finished = Some(finished);
        self
    }

    /// Record every root turn ([`TrajectorySink`]), as Node's `runTurn`.
    #[must_use]
    pub fn with_trajectories(mut self, sink: TrajectorySink) -> Self {
        self.trajectories = Some(sink);
        self
    }

    /// Also trace the recorded turns `host` admits in full.
    #[must_use]
    pub fn with_traces(mut self, host: TraceHost) -> Self {
        self.traces = Some(host);
        self
    }

    /// The recorder of a turn of `session` (`new TrajectoryRecorder` in
    /// `runTurn`): the pointer row names the turn's workspace, the user's
    /// default when the session has none (`resolveAgentScope`).
    async fn trajectory(
        &self,
        session: &SessionRow,
        user_id: &str,
        message: &str,
        opts: &MessageOptions,
    ) -> Option<TrajectoryRecorder> {
        let sink = self.trajectories.as_ref()?;
        let workspace_id = match &session.workspace_id {
            Some(w) => Some(w.clone()),
            None => trajectories::default_workspace(&sink.db, user_id).await,
        };
        let options = RecorderOptions {
            root_session_id: session.id.clone(),
            user_id: user_id.to_owned(),
            user_message: message.to_owned(),
            channel: opts.channel.clone(),
            workspace_id,
            workspace_root: (sink.root)().await,
            // "Ask my agent" in a space on another install (F-D11).
            content_storage_off: session
                .context
                .get("remoteRoom")
                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false)),
        };
        Some(TrajectoryRecorder::new(options, Arc::clone(&sink.mask)))
    }

    /// `trajectory.finalize(...)`, not awaited: recording never delays or
    /// fails the turn.
    fn finalize_trajectory(
        &self,
        recorder: Option<TrajectoryRecorder>,
        classification: Option<&Classification>,
        final_response: String,
        outcome: trajectories::Outcome,
        failure_reason: Option<String>,
    ) {
        let (Some(mut rec), Some(sink)) = (recorder, self.trajectories.as_ref()) else {
            return;
        };
        if let Some(c) = classification {
            rec.set_classification(c);
        }
        let db = sink.db.clone();
        tokio::spawn(async move {
            rec.finalize(&db, &final_response, outcome, failure_reason.as_deref())
                .await;
        });
    }

    /// `recordContextFill`.
    fn record_context_fill(&self, session_id: &str, tokens: u64, window: Option<u64>) {
        let mut fills = self
            .context_fills
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // ponytail: Node evicts its oldest entry; any entry goes here once full.
        if fills.len() >= MAX_TRACKED_FILLS
            && !fills.contains_key(session_id)
            && let Some(k) = fills.keys().next().cloned()
        {
            fills.remove(&k);
        }
        fills.insert(session_id.to_owned(), (tokens, window));
    }

    #[must_use]
    pub fn with_side_question(mut self, side: Arc<dyn SideQuestion>) -> Self {
        self.side = Some(side);
        self
    }

    /// Queue turns in `turns`, shared with whoever stops them.
    #[must_use]
    pub fn with_turns(mut self, turns: SessionTurns) -> Self {
        self.turns = turns;
        self
    }

    /// Compact the session after each answered turn, as Node's
    /// Slash commands a [`commands::CommandPort`] serves (`handleCommand`).
    #[must_use]
    pub fn with_commands(mut self, port: Arc<dyn commands::CommandPort>) -> Self {
        self.commands = Some(port);
        self
    }

    /// `maybeCompactSession` after the answer is stored.
    #[must_use]
    pub fn with_compactor(
        mut self,
        compactor: Arc<crate::session_compaction::SessionCompactor>,
    ) -> Self {
        self.compactor = Some(compactor);
        self
    }

    #[must_use]
    pub fn with_config(mut self, config: ServiceConfig) -> Self {
        self.config = config;
        self
    }

    /// Resolve the default from the host at the start of each turn.
    #[must_use]
    pub fn with_session_budget_default(mut self, budget: SessionBudgetDefault) -> Self {
        self.session_budget_default = Some(budget);
        self
    }

    fn publish(
        &self,
        kind: &str,
        source: impl Into<String>,
        user_id: &str,
        session_id: &str,
        payload: Value,
    ) {
        self.runner.hub.publish_event(NewEvent::new(
            kind,
            source,
            Some(user_id),
            Some(session_id),
            payload,
        ));
    }

    /// `handleMessage`: one message as one turn, after the session's earlier
    /// turns.
    ///
    /// # Errors
    /// The queued turn was dropped (`/stop`) before it ran.
    pub async fn handle_message(
        &self,
        session_id: &str,
        user_id: &str,
        message: &str,
        mut opts: MessageOptions,
    ) -> Result<MessageResult, TurnCancelled> {
        let reservation = opts.reservation.take();
        opts.sent_at.get_or_insert_with(chrono::Utc::now);
        let spoken = opts.spoken || opts.channel.as_deref() == Some("mobile-voice");
        // Control commands reach the session at once, never behind the running turn.
        if reservation.is_none()
            && is_session_control_message(message)
            && let Some(mut done) = self.port_command(session_id, user_id, message, &opts).await
        {
            done.spoken = spoken;
            done.control = true;
            if let Some(finished) = &self.finished {
                finished(session_id, &done);
            }
            return Ok(done);
        }
        let mut result = self
            .turns
            .run(
                session_id,
                TurnOptions {
                    owner: Some(user_id.to_owned()),
                    private: opts.internal.briefing.is_some(),
                    ..TurnOptions::default()
                },
                reservation,
                self.handle_inner(session_id, user_id, message, &opts),
            )
            .await?;
        result.spoken = spoken;
        result.internal = opts.internal.hidden();
        if let Some(finished) = &self.finished {
            finished(session_id, &result);
        }
        Ok(result)
    }

    /// Revalidate and claim a monitor wake after reaching the head of the same
    /// queue as user messages. The preparation step returns the fenced prompt.
    ///
    /// # Errors
    /// The wake is cancelled, no longer authorized, or has lost its lease.
    pub async fn handle_monitor(
        &self,
        session_id: &str,
        user_id: &str,
        generation: &str,
        prepare: impl Future<Output = Result<String, String>> + Send,
    ) -> Result<MessageResult, String> {
        let result = self
            .turns
            .run(
                session_id,
                TurnOptions {
                    owner: Some(user_id.to_owned()),
                    kind: TurnKind::Background,
                    ..TurnOptions::default()
                },
                None,
                crate::session_compaction::with_session_conversation(session_id, async {
                    let message = prepare.await?;
                    let opts = MessageOptions {
                        channel: Some("monitor".into()),
                        forced_output_mode: Some("inline"),
                        ..MessageOptions::default()
                    };
                    Ok::<_, String>(
                        self.handle_locked(session_id, user_id, &message, &opts, Some(generation))
                            .await,
                    )
                }),
            )
            .await
            .map_err(|error| error.reason)??;
        if let Some(finished) = &self.finished {
            finished(session_id, &result);
        }
        Ok(result)
    }

    /// The root worker's turn runs inside the session's conversation lock
    /// (`AgentWorker.run` → `withSessionConversation`): a compaction pass
    /// waits for the turn's snapshot, and the turn reads the pass's.
    async fn handle_inner(
        &self,
        session_id: &str,
        user_id: &str,
        message: &str,
        opts: &MessageOptions,
    ) -> MessageResult {
        // Admitted: the caller's last check, before anything is read or stored.
        let internal = &opts.internal;
        let _attendance = match &internal.attendance {
            Some(begin) => Some(begin().await),
            None => None,
        };
        for check in [&internal.before_start, &internal.prepare]
            .into_iter()
            .flatten()
        {
            if let Err(why) = check().await {
                return MessageResult::refused_before_start(session_id, &why);
            }
        }
        // A command outside the conversation lock: `/compact` takes it itself.
        if let Some(done) = self.port_command(session_id, user_id, message, opts).await {
            return done;
        }
        crate::session_compaction::with_session_conversation(
            session_id,
            Box::pin(self.handle_locked(session_id, user_id, message, opts, None)),
        )
        .await
    }

    /// `handleCommand` through the [`commands::CommandPort`]: the caller's own
    /// session only, never by mail or in a group.
    async fn port_command(
        &self,
        session_id: &str,
        user_id: &str,
        message: &str,
        opts: &MessageOptions,
    ) -> Option<MessageResult> {
        let port = self.commands.as_ref()?;
        if opts.channel.as_deref() == Some("email")
            || opts.group_context.is_some()
            || opts.guest.is_some()
        {
            return None;
        }
        let Ok(Some(session)) = self.store.session(session_id).await else {
            return None;
        };
        if session.user_id != user_id || session.kind == "room" {
            return None;
        }
        // A multi-step command (`context.activeCommand`) also takes plain
        // messages: they are its next answer, not a model turn.
        // Nor is a message in place of an earlier one: replacing ends the command.
        if !message.starts_with('/')
            && (session.context.get("activeCommand").is_none() || opts.replaces.is_some())
        {
            return None;
        }
        let workspace = opts.workspace_id.as_deref();
        let reply = match port.run(session_id, user_id, workspace, message).await {
            Some(reply) => reply,
            // `/help` and `/cancel` are nobody's: they too answer at once,
            // not after the running turn.
            None if is_session_control_message(message) => commands::answer(message)?,
            None => return None,
        };
        let mut stored = None;
        for (role, content) in [("user", message), ("assistant", reply.as_str())] {
            stored = match self
                .store
                .create_message(row(session_id, role, content, None, sent_meta(opts)), None)
                .await
            {
                Ok(cursor) => cursor.map(|c| c.id),
                Err(err) => {
                    tracing::warn!(?err, session_id, "Command reply not stored");
                    None
                }
            };
        }
        Some(
            MessageResult::plain(
                reply,
                Some(session_id),
                Classification::fixed("casual", 1.0),
            )
            .stored_as(stored),
        )
    }

    async fn handle_locked(
        &self,
        session_id: &str,
        user_id: &str,
        message: &str,
        opts: &MessageOptions,
        monitor_generation: Option<&str>,
    ) -> MessageResult {
        // The personal ownership gate: the user's own chat, never a room.
        let session = match self.store.session(session_id).await {
            Ok(Some(s))
                if s.user_id == user_id
                    && s.kind != "room"
                    && monitor_generation.is_none_or(|generation| {
                        s.kind == "chat" && s.generation() == generation
                    }) =>
            {
                s
            }
            Ok(_) => {
                return self
                    .turn_failed(
                        TurnError::Failed("Session not found".into()),
                        session_id,
                        message,
                        (false, monitor_generation),
                        opts,
                    )
                    .await;
            }
            Err(e) => {
                return self
                    .turn_failed(
                        TurnError::Failed(e),
                        session_id,
                        message,
                        (false, monitor_generation),
                        opts,
                    )
                    .await;
            }
        };
        if session.context.get("previousCompanion") == Some(&Value::Bool(true)) {
            return MessageResult::refused_before_start(
                session_id,
                "This is a previous Companion chat. Open the current Companion to continue.",
            );
        }
        // "go" after an `/intake` brief runs the brief as the model's input
        // (the plan execution of Node's `handleMessage`); the stored user row
        // stays what was typed. The brief is cleared first, so a failed clear
        // runs "go" as a plain message rather than repeating the plan later.
        let typed = message;
        let planned;
        let mut message = message;
        if opts.channel.as_deref() != Some("email")
            && let Some(brief) = plan_to_run(&session.context, typed)
        {
            let clear = serde_json::Map::from_iter([("planningState".to_owned(), Value::Null)]);
            match self
                .store
                .patch_context_if_generation(&session.id, &session.generation(), clear)
                .await
            {
                Ok(true) => {
                    planned = format!(
                        "Execute this project plan. Follow the brief and use the appropriate tools and agents:\n\n{brief}"
                    );
                    message = planned.as_str();
                }
                other => tracing::warn!(?other, "Plan state not cleared; not running the plan"),
            }
        }
        let mut saved = false;
        let mut trajectory = self.trajectory(&session, user_id, message, opts).await;
        let (channel, trigger) = turn_channel_trigger(opts);
        let span = octipus_core::telemetry::agent_run(None, &session.id, channel, trigger, None);
        let ran = self
            .run_turn(
                &session,
                user_id,
                (typed, message),
                (opts, monitor_generation),
                &mut saved,
                &mut trajectory,
            )
            .instrument(span.clone())
            .await;
        turn_ended(&span, &ran);
        let mut result = match ran {
            Ok(r) => {
                // Still here: the session was cleared or no agent ran.
                if let Some(rec) = trajectory {
                    rec.discard();
                }
                r
            }
            Err(e) => {
                self.finalize_trajectory(
                    trajectory,
                    None,
                    String::new(),
                    trajectories::Outcome::Failure,
                    Some(e.message()),
                );
                self.turn_failed(e, &session.id, typed, (saved, monitor_generation), opts)
                    .await
            }
        };
        // `saved` is the turn's user row; a refusal or a command stores its
        // own, and says so with the stored answer's id.
        result.unstored = !saved && result.message_id.is_none();
        result
    }

    #[allow(clippy::too_many_lines)] // one port of `runTurn`'s personal path
    async fn run_turn(
        &self,
        session: &SessionRow,
        user_id: &str,
        (typed, message): (&str, &str),
        (opts, monitor_generation): (&MessageOptions, Option<&str>),
        saved: &mut bool,
        trajectory: &mut Option<TrajectoryRecorder>,
    ) -> Result<MessageResult, TurnError> {
        let sid = session.id.as_str();
        let store = &self.store;
        let fail = TurnError::Failed;

        // Auto-title a session with a generic name.
        // Not after a prompt nobody typed, nor a guest's message: a guest link
        // shows the title.
        if monitor_generation.is_none()
            && !not_typed(opts)
            && opts.guest.is_none()
            && is_generic_title(session.title.as_deref().unwrap_or_default())
        {
            let auto = crate::text::js_slice(message, 0, 80).replace('\n', " ");
            let auto = crate::text::js_trim(&auto);
            if !auto.is_empty()
                && let Err(err) = store.set_title(sid, auto).await
            {
                tracing::error!(%err, "background task failed in service");
            }
        }

        // The session's cumulative token budget.
        let (mut cap, explicit) =
            session_token_budget(&session.context, self.config.max_token_budget);
        if !explicit && let Some(budget) = &self.session_budget_default {
            cap = budget().await;
        }
        let used = u64::try_from(session.token_count).unwrap_or(0);
        if cap > 0 {
            if used >= cap {
                return Ok(MessageResult::plain(
                    session_budget_message(used, cap, explicit),
                    Some(sid),
                    Classification::fixed("casual", 1.0),
                )
                .failed());
            }
            // `used >= cap * 0.8`, in integers.
            if u128::from(used) * 5 >= u128::from(cap) * 4 {
                #[allow(clippy::cast_precision_loss)]
                let pct = ((used as f64 / cap as f64) * 100.0).round();
                self.runner.hub.publish_event(turn_event_to_gateway(&TurnEvent {
                    kind: TurnEventKind::StatusUpdate,
                    session_id: sid.to_owned(),
                    user_id: user_id.to_owned(),
                    data: json!({"message": format!("Token usage at {pct}% of budget"), "stage": "budget_warning"}),
                }));
            }
        }

        let guard = guard_input(message);
        if guard.action == GuardAction::Block {
            tracing::warn!(flags = ?guard.flags, session_id = sid, "Input guard blocked message");
            let reply = block_response(guard.block_reason.unwrap_or_default());
            let mut stored = None;
            for (role, content) in [("user", message), ("assistant", reply.as_str())] {
                stored = store
                    .create_message(
                        row(sid, role, content, None, sent_meta(opts)),
                        monitor_generation,
                    )
                    .await
                    .map_err(fail)?;
            }
            return Ok(MessageResult::plain(
                reply,
                Some(sid),
                Classification {
                    complexity: Some("simple"),
                    ..Classification::fixed("casual", 1.0)
                },
            )
            .stored_as(stored.map(|c| c.id))
            .failed());
        }

        // `handleCommand` (never by mail: a command changes the account).
        if opts.channel.as_deref() != Some("email")
            && opts.group_context.is_none()
            && let Some(reply) = commands::answer(message)
        {
            let mut stored = None;
            for (role, content) in [("user", message), ("assistant", reply.as_str())] {
                stored = store
                    .create_message(row(sid, role, content, None, sent_meta(opts)), None)
                    .await
                    .map_err(fail)?;
            }
            return Ok(MessageResult::plain(
                reply,
                Some(sid),
                Classification::fixed("casual", 1.0),
            )
            .stored_as(stored.map(|c| c.id)));
        }

        // From here the message runs: what it replaces leaves the conversation
        // before anything of it is read.
        let mut attached_files = std::borrow::Cow::Borrowed(opts.attached_files.as_slice());
        let rewound;
        let session = if let Some(replaces) = &opts.replaces {
            let replaced = match store.replace_from(sid, replaces).await {
                Ok(replaced) => replaced,
                Err(why) => {
                    tracing::warn!(%why, session_id = sid, "Message not replaced");
                    let mut r = MessageResult::plain(
                        format!("Your message was not sent: {why}"),
                        Some(sid),
                        Classification::fixed("casual", 0.0),
                    )
                    .failed();
                    r.not_started = true;
                    return Ok(r);
                }
            };
            let mut payload = json!({"messageId": replaces});
            if let Some(turn) = &opts.turn_id {
                payload["turnId"] = json!(turn);
            }
            self.publish("chat.rewound", "rootAgent", user_id, sid, payload);
            attached_files = replace::classified(&opts.attached_files, &replaced).into();
            rewound = store
                .session(sid)
                .await
                .map_err(fail)?
                .ok_or_else(|| fail("Session not found".into()))?;
            &rewound
        } else {
            session
        };

        let mut classification = classify_message(message);
        let output_mode =
            if opts.channel.as_deref() == Some("email") || opts.group_context.is_some() {
                "inline"
            } else {
                opts.forced_output_mode
                    .or(classification.output_mode)
                    .unwrap_or("inline")
            };
        classification.output_mode = Some(output_mode);

        let started = Instant::now();
        let generation = if let Some(generation) = monitor_generation {
            generation.to_owned()
        } else {
            store
                .session(sid)
                .await
                .map_err(fail)?
                .map(|s| s.generation())
                .unwrap_or_default()
        };

        let (channel, trigger) = turn_channel_trigger(opts);
        let last_status = Arc::new(Mutex::new(None));
        let built = self
            .factory
            .build(&TurnPlan {
                session,
                user_id,
                message,
                classification: &classification,
                guard_flags: &guard.flags,
                output_mode,
                output_forced: opts.forced_output_mode.is_some(),
                spoken: opts.spoken || opts.channel.as_deref() == Some("mobile-voice"),
                closing: opts.closing.as_deref(),
                last_status: Arc::clone(&last_status),
                attached_files: &attached_files,
                channel: opts.channel.as_deref(),
                group_context: opts.group_context.as_deref(),
                read_only: opts.read_only,
                unattended: opts.unattended,
                model: opts.model.as_deref(),
                monitor_generation,
                trigger,
                internal: &opts.internal,
            })
            .await
            .map_err(fail)?;
        // The conversation's sticky tool groups and frozen static prompt,
        // before the worker runs (`runRootAgent`).
        if let Some(c) = built
            .composed
            .as_ref()
            .filter(|c| !c.context_patch.is_empty())
            && let Err(err) = store
                .patch_context_if_generation(sid, &generation, c.context_patch.clone())
                .await
        {
            tracing::warn!(%err, session_id = sid, "Could not record the conversation's static prompt; the next turn rebuilds it");
        }
        // `runRootAgent`'s footer sources: the summary the session carries,
        // and the classifier topic where the lite prompt routes on it.
        let mut sources = Vec::new();
        if session
            .context
            .get("checkpoint")
            .is_some_and(|c| !c.is_null())
        {
            sources.push("session summary".to_owned());
        }
        if built.lite
            && let Some(topic) = classification.topic
        {
            sources.push(format!("classifier({topic})"));
        }

        let turn = RootTurn {
            session_id: sid.to_owned(),
            user_id: user_id.to_owned(),
            workspace_id: session.workspace_id.clone(),
            message: message.to_owned(),
            role: "general".into(),
            model: built.model.clone(),
            budget: NodeBudget::root(&self.config.levels),
            spoken: opts.spoken || opts.channel.as_deref() == Some("mobile-voice"),
        };
        let extras = TurnExtras {
            model_name: built.model_name.clone(),
            model_from_workspace: built.model_from_workspace,
            run_id: Some(format!("run_{}", uuid::Uuid::new_v4())),
            origin: Some(resolve_agent_origin(
                None,
                trigger,
                Some(channel),
                &AmbientOrigin {
                    hook_id: opts.internal.hook_id.clone(),
                    ..AmbientOrigin::default()
                },
            )),
            last_status,
            topic: built.composed.as_ref().map(|c| c.lane.to_owned()),
            companion_briefing: opts.internal.briefing.is_some(),
        };
        // The `agent.run` span of `handle_locked`, which instruments this turn.
        octipus_core::telemetry::record_turn(
            &tracing::Span::current(),
            extras.run_id.as_deref(),
            extras.topic.as_deref(),
        );
        let handle = self
            .runner
            .spawn_admitted(&turn, &extras)
            .await
            .map_err(TurnError::Refused)?;
        let agent_id = handle.id();
        // Admitted from here: every early return, error or dropped (cancelled)
        // future below stops it instead of leaving it Running in its slot.
        let _admitted = StopOnDrop(Arc::clone(&handle));
        // Until it ended, a message parked for this turn may join it.
        let root_run = self.turns.root_runs(sid);
        // Stopped while it was being prepared, when it had no agent yet.
        if self.turns.is_stopped(sid) {
            handle.stop(&format!("user_stop:{user_id}"));
        }
        // The worker stores the turn's user row once it runs, with what its
        // request carried before the message (`addUserMessage`).
        // `loadHistory`: the session's transcript before this message.
        let loaded = match (&self.compactor, &opts.group_context) {
            (Some(c), None) => c.loaded_conversation(sid).await.map_err(fail)?,
            _ => crate::session_compaction::Loaded::default(),
        };
        let history: Vec<_> = loaded
            .messages
            .iter()
            .map(crate::session_compaction::native_message)
            .collect();
        let hidden = opts.internal.hidden();
        let mut user_meta = json!({"trigger": trigger});
        if not_typed(opts) {
            user_meta["automated"] = json!(true);
        }
        mark_guest(&mut user_meta, opts);
        hide(&mut user_meta, hidden);
        if !built.attachments.is_empty() {
            user_meta["attachments"] = json!(built.attachments);
        }
        // What Companion's tools hold an instruction to.
        if session
            .context
            .get("companionSupervisor")
            .is_some_and(Value::is_object)
        {
            record_sent_at(&mut user_meta, opts.sent_at);
            if let Some(reply) = &opts.internal.reply_to {
                user_meta["replyTo"] = json!(reply);
            }
        }
        let user_at = chrono::Utc::now();
        if let Some(c) = &built.composed {
            if !c.prompt_context().is_empty() {
                user_meta["promptContext"] = json!(c.prompt_context());
            }
            let composition = c.measure(message, &history, user_at);
            if let Some(tokens) = composition
                .pointer("/totals/tokens")
                .and_then(Value::as_u64)
            {
                self.record_context_fill(sid, tokens, c.context_window);
            }
            user_meta["promptComposition"] = composition;
        }
        let user_row = row(sid, "user", typed, Some(&agent_id), user_meta);
        let user_cursor = match store.create_message(user_row, Some(&generation)).await {
            Ok(Some(cursor)) => {
                *saved = true;
                if let Some(turn) = &opts.turn_id {
                    let payload = json!({"messageId": cursor.id, "turnId": turn});
                    self.publish("chat.sent", "rootAgent", user_id, sid, payload);
                }
                if let Err(err) = store.increment_message_count(sid, 0).await {
                    tracing::error!(%err, "message count update failed");
                }
                cursor
            }
            Ok(None) => {
                return Ok(MessageResult::plain(
                    CLEARED_RESPONSE,
                    Some(sid),
                    classification,
                ));
            }
            Err(e) => return Err(fail(e)),
        };
        let usage = UsageContext {
            user_id: user_id.to_owned(),
            session_id: sid.to_owned(),
            agent_id: agent_id.clone(),
            workspace_id: session.workspace_id.clone(),
            model_name: built
                .model_name
                .clone()
                .unwrap_or_else(|| built.model.clone()),
            provider: built.provider.clone(),
            hidden,
        };
        let usage_model = usage.model_name.clone();
        let sink_store = Arc::clone(store);
        let tools_sink = tool_sink(Arc::clone(store), usage.clone());
        let mut agent = built
            .agent
            .with_tool_sink(tools_sink)
            .with_usage_sink(Arc::new(move |call| {
                let (store, usage) = (Arc::clone(&sink_store), usage.clone());
                Box::pin(async move {
                    // A database outage must not fail the answer (Node logs it too).
                    if let Err(err) = store.log_usage(&usage, &call).await {
                        tracing::error!(%err, "Usage persistence failed");
                    }
                })
            }));
        agent.load_history(history);
        if let Some(rec) = trajectory.as_mut() {
            // A room's turn is not the user's alone to share.
            if let Some(host) = &self.traces
                && opts.group_context.is_none()
            {
                rec.admit(host).await;
            }
            rec.set_prompt_tier(built.lite);
            if let Some((turn_log, log)) = rec.start_root(RunInfo {
                agent_id: agent_id.clone(),
                parent_agent_id: None,
                role: turn.role.clone(),
                model_name: usage_model,
                model_id: built.model.clone(),
                provider: built.provider.clone(),
            }) {
                handle.set_turn_log(turn_log);
                agent = agent.with_log(log);
            }
        }
        let requeues = opts.unread_steers == UnreadSteers::Requeued && self.followups.is_some();
        if requeues {
            agent.steering().puts_back();
        }
        let stops = self.stops(sid, user_id);
        let ran = self
            .runner
            .run_spawned(&turn, agent, Arc::clone(&handle), &extras)
            .await;
        drop(root_run);
        // Still in the turn's place: an unread steer goes back before the
        // next kept message is claimed. A stop drops them, as it drops the queue.
        // A Stop & send keeps them: the person stopped the run to send one.
        let send_stop = self
            .send_stops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ran.agent_id);
        if requeues && (ran.outcome != TurnOutcome::Cancelled || send_stop) {
            self.requeue_unread(sid, (user_id, stops), &ran.agent_id, &ran.unread)
                .await;
        }
        if ran.outcome == TurnOutcome::Success
            && let Err(err) = store.increment_message_count(sid, ran.answer_tokens).await
        {
            tracing::error!(%err, "message count update failed");
        }
        if ran.outcome != TurnOutcome::Success {
            // A failed or stopped root has no sources to cite.
            sources.clear();
        }

        let checked = guard_output(&ran.response, &guard.flags);
        if let Some(why) = checked.replaced {
            tracing::warn!(
                flags = why,
                session_id = sid,
                "Output guard replaced rootAgent response"
            );
        }
        let mut answer = strip_swarm_scaffolding(&checked.response);

        let active = store.session(sid).await.map_err(fail)?;
        if active
            .as_ref()
            .map(SessionRow::generation)
            .unwrap_or_default()
            != generation
        {
            return Ok(MessageResult::plain(
                CLEARED_RESPONSE,
                Some(sid),
                classification,
            ));
        }
        let show_sources = active
            .as_ref()
            .and_then(|s| s.metadata.get("showSources"))
            .and_then(Value::as_bool)
            != Some(false);
        if show_sources && opts.group_context.is_none() {
            answer = append_sources(&answer, &sources);
        }
        let media = crate::turn_media::take_turn_media(extras.run_id.as_deref());
        let mut answer_meta = hidden_meta(hidden);
        if !media.is_empty() {
            let stored: Vec<Value> = media.iter().map(TurnMediaItem::stored_json).collect();
            answer_meta["attachments"] = Value::Array(stored);
        }
        let apps = crate::turn_media::take_turn_apps(extras.run_id.as_deref());
        if !apps.is_empty() {
            answer_meta["mcpApps"] = json!(apps);
        }
        let stored = store
            .create_message(
                row(sid, "assistant", &answer, Some(&ran.agent_id), answer_meta),
                Some(&generation),
            )
            .await
            .map_err(fail)?;
        let Some(answer_cursor) = stored else {
            return Ok(MessageResult::plain(
                CLEARED_RESPONSE,
                Some(sid),
                classification,
            ));
        };
        if ran.outcome == TurnOutcome::Success
            && let Some(answered) = &built.answered
        {
            answered().await;
        }
        // The worker's native conversation snapshot, acknowledged up to the
        // answer row (`AgentWorker.run`, `acknowledgeProviderTurn`).
        if let Some(c) = built
            .composed
            .as_ref()
            .filter(|_| ran.outcome == TurnOutcome::Success && opts.group_context.is_none())
        {
            let at = |t: chrono::DateTime<chrono::Utc>| {
                t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            };
            // `AgentWorker.run` saves its whole conversation: what
            // `loadHistory` read (snapshot plus unseen rows, or checkpoint
            // summary plus rows), then this turn.
            let mut messages = loaded.messages;
            let mut asked = json!({"role": "user", "content": c.user_content(message), "timestamp": at(user_at), "sourceMessageId": user_cursor.id});
            let shown = crate::session_compaction::stored_media(Some(&json!(built.attachments)));
            crate::session_compaction::refer_to_media(&mut asked, &shown);
            messages.push(asked);
            let now = at(chrono::Utc::now());
            messages.extend(ran.transcript.iter().map(|m| {
                let mut v =
                    json!({"role": m.role.as_str(), "content": m.content, "timestamp": now});
                if !m.tool_calls.is_empty() {
                    v["toolCalls"] = json!(
                        m.tool_calls
                            .iter()
                            .map(|t| json!({"id": t.id, "name": t.name, "arguments": t.arguments}))
                            .collect::<Vec<_>>()
                    );
                }
                if let Some(id) = &m.tool_call_id {
                    v["toolCallId"] = json!(id);
                }
                crate::session_compaction::refer_to_media(&mut v, &m.media);
                v
            }));
            messages.push(json!({"role": "assistant", "content": ran.response, "timestamp": at(chrono::Utc::now())}));
            let mut snapshot = json!({
                "generation": generation,
                "model": built.model,
                "modelName": built.model_name,
                "lane": c.lane,
                "ownerAgentId": ran.agent_id,
                "acknowledged": {"id": answer_cursor.id, "createdAt": answer_cursor.created_at},
                "prefixFingerprint": c.prefix_fingerprint(),
                "messages": crate::session_compaction::cap_native_snapshot(messages),
            });
            if let Some(id) = loaded.checkpoint_id {
                snapshot["checkpointId"] = id;
            }
            let mut patch = Map::new();
            patch.insert("nativeConversation".into(), snapshot);
            if let Err(err) = store
                .patch_context_if_generation(sid, &generation, patch)
                .await
            {
                tracing::warn!(%err, session_id = sid, "native conversation snapshot not stored");
            }
        }
        if let Err(err) = store.increment_message_count(sid, 0).await {
            tracing::error!(%err, "message count update failed");
        }
        // Between turns, not awaited: the answer does not wait on a summary.
        if opts.group_context.is_none()
            && let Some(compactor) = &self.compactor
        {
            let (compactor, sid) = (Arc::clone(compactor), sid.to_owned());
            tokio::spawn(async move {
                if let Err(err) = compactor
                    .maybe_compact_session(
                        &sid,
                        crate::session_compaction::CompactOptions::default(),
                    )
                    .await
                {
                    tracing::error!(%err, session_id = sid, "Session compaction failed");
                }
            });
        }
        self.finalize_trajectory(
            trajectory.take(),
            Some(&classification),
            answer.clone(),
            match ran.outcome {
                TurnOutcome::Success => trajectories::Outcome::Success,
                TurnOutcome::Failed => trajectories::Outcome::Failure,
                TurnOutcome::Cancelled => trajectories::Outcome::Cancelled,
            },
            None,
        );
        Ok(MessageResult {
            response: answer,
            session_id: Some(sid.to_owned()),
            agent_id: Some(ran.agent_id),
            outcome: Some(ran.outcome),
            classification,
            latency_ms: Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
            limit: None,
            not_started: false,
            unstored: false,
            spoken: false,
            media,
            apps,
            internal: false,
            message_id: Some(answer_cursor.id),
            control: false,
        })
    }

    /// `turnFailed`: a spend-budget or quota refusal is stored and answered
    /// with its text; anything else is "I encountered an error …".
    async fn turn_failed(
        &self,
        error: TurnError,
        session_id: &str,
        message: &str,
        (saved, monitor_generation): (bool, Option<&str>),
        opts: &MessageOptions,
    ) -> MessageResult {
        let hidden = opts.internal.hidden();
        let fixed = Classification::fixed("casual", 0.0);
        let (text, code) = match error {
            TurnError::Refused(SpawnRefused::Quota(t)) => (t, "QUOTA_EXCEEDED"),
            TurnError::Refused(SpawnRefused::SpendBudget(t)) => (t, "SPEND_BUDGET_EXCEEDED"),
            TurnError::Refused(SpawnRefused::Concurrency(e)) => {
                tracing::error!(error = %e, session_id, "handleMessage failed");
                let mut r = MessageResult::plain(
                    format!("I encountered an error processing your message: {e}"),
                    None,
                    fixed,
                )
                .failed();
                r.not_started = !saved;
                return r;
            }
            TurnError::Failed(e) => {
                tracing::error!(error = %e, session_id, "handleMessage failed");
                return MessageResult::plain(
                    format!("I encountered an error processing your message: {e}"),
                    None,
                    fixed,
                )
                .failed();
            }
        };
        tracing::warn!(session_id, code, "handleMessage refused by a limit");
        // ponytail: the structured reason (limit, spend, reset) is the
        // provider's text only until the quota/spend providers are ported.
        let limit = json!({"code": code});
        // A guest's message is stored only once it runs: refused, it waits
        // for the owner again (docs/GUEST-LINKS.md), so nothing is stored.
        if opts.guest.is_some() && !saved {
            let mut r = MessageResult::plain(text, Some(session_id), fixed).failed();
            r.limit = Some(limit);
            return r;
        }
        let mut rows = Vec::new();
        if !saved {
            let mut asked = sent_meta(opts);
            hide(&mut asked, hidden);
            rows.push(row(session_id, "user", message, None, asked));
        }
        let mut meta = json!({"limit": limit});
        hide(&mut meta, hidden);
        rows.push(row(session_id, "assistant", &text, None, meta));
        let mut stored = None;
        for r in rows {
            match self.store.create_message(r, monitor_generation).await {
                Ok(cursor) => stored = cursor.map(|c| c.id),
                Err(err) => {
                    tracing::warn!(%err, session_id, "Could not persist the limit refusal");
                    stored = None;
                    break;
                }
            }
        }
        let mut r = MessageResult::plain(text, Some(session_id), fixed)
            .stored_as(stored)
            .failed();
        r.limit = Some(limit);
        r
    }

    /// `findSteeringTarget` + `steerRunningRootAgent`: hand `content` to the
    /// session's running root agent of `user_id`, and store it, or say why not.
    pub async fn steer_running_root(
        &self,
        session_id: &str,
        user_id: &str,
        content: &str,
    ) -> SteerAttempt {
        self.steer_root_as(session_id, user_id, content, SteerFrom::default())
            .await
    }

    /// Whether a turn runs in the session now, also one still starting its
    /// root agent: a message sent now waits for it.
    #[must_use]
    pub fn has_running_root(&self, session_id: &str) -> bool {
        self.turns.is_running(session_id)
            || self
                .runner
                .manager
                .get_by_session(session_id)
                .iter()
                .any(|a| {
                    let c = a.context();
                    a.status() == AgentStatus::Running && c.root && !c.companion_briefing
                })
    }

    /// Context for the session's running root turn (S11): what others post
    /// in its group thread or room meanwhile. Not stored, not guidance; it
    /// reaches the model at its next call. False: no root runs, it is
    /// finishing, or it is a CLI, which never reads notes.
    #[must_use = "false: nobody read the note"]
    pub fn note_root(&self, session_id: &str, text: String) -> bool {
        let steering = self
            .runner
            .manager
            .get_by_session(session_id)
            .into_iter()
            .filter(|a| {
                let c = a.context();
                a.status() == AgentStatus::Running && c.root && !c.companion_briefing
            })
            .find_map(|a| self.runner.steering(&a.id()));
        steering.is_some_and(|s| s.note(text))
    }

    /// A steer from a sender outside the chat socket (S9): a channel's
    /// `/steer` or `POST /api/chat` with a `mode`. It goes to the person's
    /// running root turn and is stored like a composer steer, and their
    /// open chats see it (`chat.message`, `injected`).
    pub async fn steer_from(
        &self,
        session_id: &str,
        user_id: &str,
        content: &str,
        source: &str,
    ) -> SteerAttempt {
        let mut steer = self
            .steer_root_as(
                session_id,
                user_id,
                content,
                SteerFrom {
                    source,
                    ..SteerFrom::default()
                },
            )
            .await;
        // A turn that has not started its root agent yet still runs: the
        // message would wait for it.
        if !steer.steered && !steer.running && self.turns.is_running(session_id) {
            steer.running = true;
            if !content.trim_start().starts_with('/') && !is_session_control_message(content) {
                steer.reason = Some(STILL_STARTING.into());
            }
        }
        if steer.steered {
            // `from`: not the person's own composer, so clients show the text.
            let mut payload =
                json!({"role": "user", "content": content, "injected": true, "from": source});
            if let Some(id) = &steer.message_id {
                payload["messageId"] = json!(id);
            }
            self.publish(
                "chat.message",
                format!("steer:{source}"),
                user_id,
                session_id,
                payload,
            );
        }
        steer
    }

    /// Why nothing running takes the user's message: their own turn may be
    /// reserved with its agent not running yet.
    fn no_turn_reason(&self, session_id: &str, user_id: &str) -> &'static str {
        let starting = self
            .turns
            .joinable_turn(session_id)
            .is_some_and(|(_, o)| o.as_deref() == Some(user_id));
        if starting {
            STILL_STARTING
        } else {
            "No turn is running in this session."
        }
    }

    /// [`Self::steer_running_root`], with the client's id for the message and
    /// the client it came from: an unread steer is queued again with them (S8).
    async fn steer_root_as(
        &self,
        session_id: &str,
        user_id: &str,
        content: &str,
        from: SteerFrom<'_>,
    ) -> SteerAttempt {
        let running: Vec<_> = self
            .runner
            .manager
            .get_by_session(session_id)
            .into_iter()
            .filter(|a| {
                let c = a.context();
                a.status() == AgentStatus::Running && c.root && !c.companion_briefing
            })
            .collect();
        let any = !running.is_empty();
        // Only the caller's own turn takes their guidance.
        let target = running
            .iter()
            .filter(|a| a.context().user_id == user_id)
            .find_map(|a| self.runner.steering(&a.id()).map(|s| (Arc::clone(a), s)));
        // Slash commands reach the command registry, never the model.
        if content.trim_start().starts_with('/') || is_session_control_message(content) {
            return SteerAttempt::no(any, "A command is never steered into a running turn.");
        }
        if !any {
            return SteerAttempt::no(false, self.no_turn_reason(session_id, user_id));
        }
        if !running.iter().any(|a| a.context().user_id == user_id) {
            return SteerAttempt::no(
                true,
                "The running turn is another member's; this message waits its turn.",
            );
        }
        let Some((agent, steering)) = target else {
            return SteerAttempt::no(true, "The running agent cannot take guidance.");
        };
        if guard_input(content).action == GuardAction::Block {
            tracing::warn!(
                session_id,
                "Input guard blocked a steering message — routing through normal path"
            );
            return SteerAttempt::no(true, "The input guard blocked this message.");
        }
        // Files are read as the running turn takes them, or the message
        // runs as its own turn.
        let (message, mut meta) = if from.files.is_empty() {
            (Message::user(content), json!({}))
        } else {
            let Some(reader) = steering.files() else {
                return SteerAttempt::no(
                    true,
                    "The running agent takes no files mid-turn; the message runs as its own turn.",
                );
            };
            match reader.attach(from.files, content).await {
                Ok((block, files)) => {
                    let mut message = Message::user(format!("{content}{block}"));
                    message.media = files.media;
                    (message, json!({ "attachments": files.stored }))
                }
                Err(err) => {
                    tracing::warn!(%err, session_id, "A steer's files could not be read; it runs as its own turn");
                    return SteerAttempt::no(
                        true,
                        "The files could not be read for the running turn; the message runs as its own turn.",
                    );
                }
            }
        };
        let attempt = hand_over(&steering, message, || {
            agent.status() != AgentStatus::Running
        });
        if !attempt.steered {
            return attempt;
        }
        record_sent_at(&mut meta, from.sent_at);
        let stored = self
            .store
            .create_message(row(session_id, "user", content, None, meta), None)
            .await;
        let cursor = match &stored {
            Ok(Some(cursor)) => Some(cursor.clone()),
            _ => None,
        };
        let counted = match stored {
            Ok(_) => self.store.increment_message_count(session_id, 0).await,
            Err(e) => Err(e),
        };
        if let Err(err) = counted {
            tracing::error!(%err, session_id, "failed to persist steered user message");
        }
        let mut attempt = attempt;
        let Some(cursor) = cursor else {
            return attempt;
        };
        attempt.message_id = Some(cursor.id.clone());
        self.label_steer(
            session_id,
            user_id,
            &steering,
            (&cursor, content),
            from,
            attempt,
        )
        .await
    }

    /// Label a stored steer for S8. An unconfirmed one is never put back:
    /// its sender was told to send it again if it was not acted on. One the
    /// turn ended on unread, before it was labelled, is not steered after all.
    async fn label_steer(
        &self,
        session_id: &str,
        user_id: &str,
        steering: &Steering,
        (cursor, content): (&MessageCursor, &str),
        from: SteerFrom<'_>,
        attempt: SteerAttempt,
    ) -> SteerAttempt {
        // An unconfirmed steer is never put back: the sender was told to
        // send it again if it was not acted on.
        let Some(ticket) = attempt.ticket.filter(|_| attempt.running) else {
            return attempt;
        };
        let sent_at = from
            .sent_at
            .or_else(|| {
                chrono::DateTime::parse_from_rfc3339(&cursor.created_at)
                    .ok()
                    .map(|t| t.with_timezone(&chrono::Utc))
            })
            .unwrap_or_else(chrono::Utc::now);
        let late = steering.label(
            ticket,
            crate::steering::SteerLabel {
                message_id: cursor.id.clone(),
                owner_id: user_id.to_owned(),
                turn_id: from.turn_id.map(str::to_owned),
                source: from.source.to_owned(),
                sent_at,
                spoken: from.spoken,
                output_mode: from.output_mode.map(str::to_owned),
                workspace_id: from.workspace_id.map(str::to_owned),
                requeue: from.requeue,
                notify: from.notify,
                files: (!from.files.is_empty()).then(|| crate::steering::SentFiles {
                    file_refs: from.files.to_vec(),
                    content: content.to_owned(),
                }),
            },
        );
        // The turn ended while the row was stored, and never read it: the
        // row leaves the conversation and the send goes on as not steered.
        if late.is_some() {
            match self.store.take_out_message(session_id, &cursor.id).await {
                Ok(true) => {
                    return SteerAttempt::no(
                        false,
                        "The running turn ended before it read the message.",
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(%err, session_id, "A steer the turn never read stays in the conversation");
                }
            }
            // Not read, and not queued: the sender is told it may not have been.
            let mut attempt = attempt;
            attempt.running = false;
            attempt.reason = Some(STEER_UNCONFIRMED.to_owned());
            return attempt;
        }
        attempt
    }

    /// `sessionAccessError`: `None` when the connection may use the session
    /// (its own, or one that does not exist yet). A failed lookup refuses.
    async fn access_error(&self, session_id: &str, user_id: &str) -> Option<&'static str> {
        match self.store.session(session_id).await {
            Ok(Some(s)) if s.user_id != user_id || s.kind == "room" => Some("Session not found"),
            Ok(_) => None,
            Err(err) => {
                tracing::error!(%err, session_id, "session access check failed");
                Some("Session not found")
            }
        }
    }

    /// Stop the session's running turn for a `restart` send (only the
    /// caller's own turn, and only the caller's agents).
    fn interrupt(&self, session_id: &str, user_id: &str) -> &'static str {
        let agents = self.runner.manager.turn_agents(session_id);
        let Some(root) = agents
            .iter()
            .find(|a| a.status() == AgentStatus::Running && a.context().root)
        else {
            return "idle";
        };
        if root.context().user_id != user_id {
            return "not_yours";
        }
        for a in &agents {
            if a.context().user_id == user_id {
                self.runner.manager.stop(&a.id(), true, Some(user_id));
            }
        }
        "stopped"
    }

    /// `handleChatSend` (and `handleChatSteer`, a text-only send): steer,
    /// queue or restart, run the turn, tell its end
    /// ([`Self::publish_turn_end`]). Frames for this connection only go to `reply`.
    #[allow(clippy::too_many_lines)] // one port of handleChatSend
    pub async fn chat_send(
        &self,
        conn: &ChatConnection,
        send: ChatSend,
        reply: &(dyn Fn(Value) + Sync),
    ) {
        let sid = send.session_id.as_str();
        let with_turn = |mut v: Value| {
            if let Some(t) = &send.turn_id {
                v["turnId"] = json!(t);
            }
            v
        };
        if let Some(refused) = self.access_error(sid, &conn.user_id).await {
            reply(with_turn(
                json!({"type": "error", "code": "SESSION_NOT_FOUND", "message": refused, "sessionId": sid}),
            ));
            return;
        }
        // A message in place of an earlier one runs at once: the answer it
        // would wait for is among what it replaces.
        let mode = if send.replaces.is_some() {
            "restart".into()
        } else {
            send.mode.clone().unwrap_or_else(|| "auto".into())
        };
        let deliver = |outcome: &str, ahead: Option<usize>, reason: Option<&str>| {
            let mut f = json!({"type": "chat.delivery", "sessionId": sid, "mode": mode, "outcome": outcome});
            if let Some(a) = ahead {
                f["ahead"] = json!(a);
            }
            if let Some(r) = reason {
                f["reason"] = json!(r);
            }
            if is_session_control_message(&send.content) {
                f["control"] = json!(true);
            }
            reply(with_turn(f));
        };

        if let Some(replaces) = &send.replaces {
            // Before the running turn is stopped for it.
            let refused = if send.content.trim_start().starts_with('/') {
                Err("A command cannot take the place of a message.".to_owned())
            } else {
                self.store.check_replaceable(sid, replaces).await
            };
            if let Err(why) = refused {
                deliver("refused", None, Some(&why));
                return;
            }
        }

        let mut queued_because = None;
        let mut parked_for: Option<(ParkedWait, ParkedRow)> = None;
        let mut kept = None;
        if mode == "auto" || mode == "steer" {
            // Uploads not yet stored as session files are never steered.
            let uploads = send.has_files && send.file_refs.is_empty();
            let owner = conn.user_id.as_str();
            // The owner's own turn, reserved, its root not ended (S5 point 5).
            let joinable = || {
                self.turns
                    .joinable_turn(sid)
                    .filter(|(_, o)| o.as_deref() == Some(owner))
                    .map(|(turn, _)| turn)
            };
            let steer = if uploads {
                SteerAttempt::no(
                    self.turns.is_running(sid),
                    "A message with uploads is never steered; it runs as its own turn.",
                )
            } else if self.parked_ahead(sid, owner) && joinable().is_some() {
                // Behind messages parked for this turn: it joins after them.
                SteerAttempt::no(false, PARKED)
            } else {
                self.steer_root_as(
                    sid,
                    owner,
                    &send.content,
                    SteerFrom {
                        turn_id: send.turn_id.as_deref(),
                        source: &conn.client_type,
                        sent_at: None,
                        spoken: send.spoken,
                        output_mode: send.output_mode.as_deref(),
                        workspace_id: send.workspace_id.as_deref(),
                        requeue: true,
                        notify: send.notify,
                        files: &send.file_refs,
                    },
                )
                .await
            };
            if steer.steered {
                let mut payload =
                    json!({"role": "user", "content": send.content, "injected": true});
                if send.spoken {
                    payload["spoken"] = json!(true);
                }
                // Its row and turn: what a client drops if it goes back to the queue.
                if let Some(id) = &steer.message_id {
                    payload["messageId"] = json!(id);
                }
                if let Some(t) = &send.turn_id {
                    payload["turnId"] = json!(t);
                }
                self.publish(
                    "chat.message",
                    format!("steer:{}", conn.connection_id),
                    owner,
                    sid,
                    payload,
                );
                deliver("steered", None, steer.reason.as_deref());
                return;
            }
            // Its agent has not started: the message is kept on its row and
            // joins the turn once it runs, `auto` and `steer` alike (a
            // `steer` only where rows are kept).
            if !steer.running
                && !uploads
                && !send.content.trim_start().starts_with('/')
                && !is_session_control_message(&send.content)
                && (mode == "auto" || self.followups.is_some())
                && let Some(turn) = joinable()
            {
                let entry = self.park(sid, owner);
                let wait = ParkedWait {
                    turn,
                    stops: self.stops(sid, owner),
                    token: entry.token,
                };
                parked_for = Some((wait, entry));
            }
            if mode == "steer" && parked_for.is_none() {
                let command = send.content.trim_start().starts_with('/')
                    || is_session_control_message(&send.content);
                let reason = if !steer.running && !command && joinable().is_some() {
                    Some(STILL_STARTING)
                } else {
                    steer.reason.as_deref()
                };
                deliver("refused", None, reason);
                return;
            }
            if steer.running {
                queued_because = steer.reason;
            }
        }

        let mut reservation = None;
        let mut interrupted = None;
        let mut busy_before = false;
        if mode == "restart" && !send.content.trim_start().starts_with('/') {
            busy_before = self.turns.is_running(sid);
            reservation = Some(self.turns.reserve(
                sid,
                TurnOptions {
                    front: true,
                    owner: Some(conn.user_id.clone()),
                    kind: TurnKind::Message,
                    private: false,
                },
            ));
            let outcome = self.interrupt(sid, &conn.user_id);
            if outcome == "not_yours" {
                reservation = None;
            }
            interrupted = Some(outcome);
        }
        // Kept before it waits (S5): not a command, not a restart.
        // Held until its position is noted: a put-back (S8) moves positions.
        let mut edits = None;
        let durable = match &self.followups {
            Some(store) if reservation.is_none() && !is_session_control_message(&send.content) => {
                edits = Some(self.queue_edits.lock().await);
                let new = followups::NewFollowup {
                    session_id: sid.to_owned(),
                    owner_id: conn.user_id.clone(),
                    content: send.content.clone(),
                    has_files: send.has_files,
                    file_refs: send.file_refs.clone(),
                    mode: mode.clone(),
                    turn_id: send.turn_id.clone(),
                    spoken: send.spoken,
                    output_mode: send.output_mode.clone(),
                    source: conn.client_type.clone(),
                    workspace_id: send.workspace_id.clone(),
                    notify: send.notify,
                };
                match store.add(&new).await {
                    Ok(row) => Some((Arc::clone(store), row)),
                    Err(err) => {
                        tracing::warn!(%err, session_id = sid, "Queued message not kept; it waits in memory only");
                        // Not held through the turn: its end puts steers back under it.
                        edits = None;
                        None
                    }
                }
            }
            _ => None,
        };
        if durable.is_none() && parked_for.take().is_some() && mode == "steer" {
            // Not kept: a `steer` never runs as its own turn.
            deliver("refused", None, Some(STILL_STARTING));
            return;
        }
        if interrupted == Some("stopped") {
            deliver("restarted", None, None);
        } else {
            let running = usize::from(self.turns.is_running(sid));
            let ahead = if is_session_control_message(&send.content) {
                0
            } else if reservation.is_some() {
                usize::from(busy_before)
            } else {
                running + self.turns.queued(sid)
            };
            let reason = if send.replaces.is_some() && ahead == 0 {
                None
            } else if mode == "restart" {
                Some(match interrupted {
                    None => "A command is never a restart.",
                    Some("not_yours") => {
                        "The running turn is another member's; this message waits its turn."
                    }
                    _ if ahead > 0 => {
                        "The running turn had no agent to stop yet; this message runs next."
                    }
                    _ => "No turn was running to restart.",
                })
            } else {
                queued_because.as_deref()
            };
            if let Some((_, row)) = &durable {
                let mut f = json!({"type": "chat.delivery", "sessionId": sid, "mode": mode,
                    "outcome": "queued", "ahead": ahead, "followupId": row.id});
                if parked_for.is_some() {
                    f["parked"] = json!(true);
                    let behind = self.owner_root_runs(sid, &conn.user_id);
                    f["reason"] = json!(if behind { PARKED_BEHIND } else { PARKED });
                } else if let Some(r) = reason {
                    f["reason"] = json!(r);
                }
                kept = Some(with_turn(f));
            } else {
                // Its place first: after the answer the next message comes in.
                if reservation.is_none() && !is_session_control_message(&send.content) {
                    reservation = Some(self.turns.reserve(
                        sid,
                        TurnOptions {
                            owner: Some(conn.user_id.clone()),
                            ..TurnOptions::default()
                        },
                    ));
                }
                deliver("queued", Some(ahead), reason);
            }
        }
        if let Some((store, row)) = durable {
            // Noted and reserved with no await between, so a `/stop` sees both
            // or neither (see `stop_queued`).
            self.note_kept(sid, &conn.user_id, row.position);
            drop(edits);
            let place = self.turns.reserve(
                sid,
                TurnOptions {
                    owner: Some(conn.user_id.clone()),
                    ..TurnOptions::default()
                },
            );
            // Its place first: after the answer the next message comes in.
            if let Some(kept) = kept {
                reply(kept);
            }
            self.publish_queue(sid, &conn.user_id).await;
            // Dropped by `/stop`: the stop answers for the kept rows it
            // cancels (`chat.error` with each row's turn), not this place,
            // whose message may already have run in another's place.
            let waits = Box::pin(self.run_followup(&*store, sid, &conn.user_id, place));
            // Its place in the parked order lasts as long as its wait.
            let parked = async {
                if let Some((wait, _entry)) = parked_for {
                    self.promote_when_started(&*store, conn, sid, &row.id, wait, reply)
                        .await;
                }
            };
            let (ran, ()) = tokio::join!(waits, parked);
            if ran.is_err() {
                tracing::info!(connection_id = %conn.connection_id, session_id = sid, "Queued chat message dropped by stop");
            }
            return;
        }

        let forced = match send.output_mode.as_deref() {
            Some("inline") => Some("inline"),
            Some("file") => Some("file"),
            _ => None,
        };
        let opts = MessageOptions {
            channel: Some(conn.client_type.clone()),
            forced_output_mode: forced,
            spoken: send.spoken,
            reservation,
            attached_files: send.file_refs.clone(),
            replaces: send.replaces.clone(),
            turn_id: send.turn_id.clone(),
            unread_steers: UnreadSteers::Requeued,
            workspace_id: send.workspace_id.clone(),
            ..MessageOptions::default()
        };
        // Boxed: the turn's future (the whole agent loop) is large.
        let ended = Box::pin(self.handle_message(sid, &conn.user_id, &send.content, opts)).await;
        let returned = self.take_untasked(sid);
        if let Err(cancelled) = &ended {
            tracing::info!(connection_id = %conn.connection_id, session_id = sid, "Queued chat message dropped by stop");
            reply(with_turn(
                json!({"type": "error", "code": "CHAT_CANCELLED", "message": cancelled.reason, "sessionId": sid}),
            ));
        }
        self.publish_turn_end(&conn.user_id, sid, send.turn_id.as_deref(), false, &ended)
            .await;
        self.notify_turn_end(send.notify, &conn.user_id, sid, &ended);
        self.run_put_back(sid, returned).await;
    }

    /// What every connection of the user is told when a turn ends, whichever
    /// way it was sent (`chat.send`, `POST /api/chat`): `chat.response` and
    /// `session.stats`, or `chat.error` for one dropped from the queue. A
    /// turn whose rows stay out of the chat (`InternalTurn::hidden`) is never
    /// told. The caller has checked that the session is the user's.
    ///
    /// Two marks tell the clients what this end is not. `control`: the answer
    /// of a command that did not wait for the running turn, which goes on.
    /// `oneShot`: a program asked (an eval run, an MCP client), so nobody is
    /// to be notified.
    pub async fn publish_turn_end(
        &self,
        user_id: &str,
        session_id: &str,
        turn_id: Option<&str>,
        one_shot: bool,
        ended: &Result<MessageResult, TurnCancelled>,
    ) {
        let (kind, mut payload) = match ended {
            Ok(result) if result.internal => return,
            Ok(result) => ("chat.response", json!({"response": result.to_json()})),
            Err(cancelled) => (
                "chat.error",
                json!({"error": cancelled.reason, "cancelled": true}),
            ),
        };
        if let Some(turn) = turn_id {
            payload["turnId"] = json!(turn);
        }
        if ended.as_ref().is_ok_and(|r| r.control) {
            payload["control"] = json!(true);
        }
        if one_shot {
            payload["oneShot"] = json!(true);
        }
        self.publish(kind, "rootAgent", user_id, session_id, payload);
        if ended.is_ok() {
            self.publish_session_stats(user_id, session_id).await;
        }
    }

    fn notify_turn_end(
        &self,
        asked: bool,
        user_id: &str,
        session_id: &str,
        ended: &Result<MessageResult, TurnCancelled>,
    ) {
        if let Some(notify) = self.notify.as_ref().filter(|_| asked) {
            notify(user_id, session_id, ended);
        }
    }

    /// The owner's turn came up: run their first kept message, which is not
    /// always the one that took this place (a move changes the order, an
    /// edit holds it). Nothing runs when nothing is pending any more.
    ///
    /// # Errors
    /// The place was dropped by `/stop` before it ran.
    async fn run_followup(
        &self,
        store: &dyn FollowupStore,
        sid: &str,
        owner: &str,
        mut place: TurnReservation,
    ) -> Result<(), TurnCancelled> {
        place.ready().await?;
        let row = loop {
            let changed = self.queue_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match store
                .claim_next(sid, owner, self.queue_fence(sid, owner))
                .await
            {
                Ok(followups::Claim::Row(row)) => break row,
                Ok(followups::Claim::Held(wait)) => {
                    tokio::select! {
                        () = &mut changed => {}
                        () = tokio::time::sleep(wait) => {}
                    }
                }
                // A promotion in flight may put its row back: wait for it.
                Ok(followups::Claim::Empty) if self.is_promoting(sid, owner) => {
                    tokio::select! {
                        () = &mut changed => {}
                        () = tokio::time::sleep(Duration::from_secs(30)) => {}
                    }
                }
                Ok(followups::Claim::Empty) => return Ok(()),
                Err(err) => {
                    tracing::error!(%err, session_id = sid, "Could not read the queued messages; the turn is skipped");
                    return Ok(());
                }
            }
        };
        self.publish_queue(sid, owner).await;
        let opts = MessageOptions {
            channel: Some(row.source.clone()),
            forced_output_mode: match row.output_mode.as_deref() {
                Some("inline") => Some("inline"),
                Some("file") => Some("file"),
                _ => None,
            },
            spoken: row.spoken,
            reservation: Some(place),
            attached_files: row.file_refs.clone(),
            turn_id: row.turn_id.clone(),
            unread_steers: UnreadSteers::Requeued,
            workspace_id: row.workspace_id.clone(),
            sent_at: Some(row.created_at),
            ..MessageOptions::default()
        };
        let ran = Box::pin(self.handle_message(sid, owner, &row.content, opts)).await;
        let returned = self.take_untasked(sid);
        if let Err(err) = store.dispatched(&row.id).await {
            tracing::warn!(%err, session_id = sid, followup_id = %row.id, "Queued message not marked as sent");
        }
        self.publish_queue(sid, owner).await;
        self.publish_turn_end(owner, sid, row.turn_id.as_deref(), false, &ran)
            .await;
        self.notify_turn_end(row.notify, owner, sid, &ran);
        self.run_returned(store, sid, returned).await;
        ran?;
        Ok(())
    }

    /// Run what [`Self::take_untasked`] gave the caller, once it has told the
    /// person how its own turn ended.
    pub async fn run_put_back(&self, sid: &str, returned: Vec<String>) {
        if let Some(store) = self.followups.clone() {
            self.run_returned(&*store, sid, returned).await;
        }
    }

    /// Run the steers a turn put back in the queue (S8): a place each, taken
    /// now behind the ones already waiting. Which place claims which row
    /// does not matter: each claims its owner's first row.
    async fn run_returned(&self, store: &dyn FollowupStore, sid: &str, returned: Vec<String>) {
        let places: Vec<_> = returned
            .into_iter()
            .map(|owner| {
                let place = self.turns.reserve(
                    sid,
                    TurnOptions {
                        owner: Some(owner.clone()),
                        ..TurnOptions::default()
                    },
                );
                (owner, place)
            })
            .collect();
        for (owner, place) in places {
            if Box::pin(self.run_followup(store, sid, &owner, place))
                .await
                .is_err()
            {
                tracing::info!(
                    session_id = sid,
                    "A steer put back in the queue was dropped by stop"
                );
            }
        }
    }

    /// Put the person's steers the turn never read back into the queue,
    /// where they would stand had they been kept when sent, and take their
    /// rows out of the conversation: each runs as its own message (S8).
    /// Without a queue they stay as they are.
    async fn requeue_unread(
        &self,
        sid: &str,
        (owner, stops): (&str, u64),
        agent_id: &str,
        unread: &[crate::steering::UnreadSteer],
    ) {
        let Some(store) = &self.followups else {
            return;
        };
        let mut put_back = false;
        for steer in unread {
            let label = &steer.label;
            // Only the turn's owner steers it; a sender off the socket stays put.
            if label.owner_id != owner || !label.requeue {
                continue;
            }
            let new = followups::NewFollowup {
                session_id: sid.to_owned(),
                owner_id: label.owner_id.clone(),
                content: label
                    .files
                    .as_ref()
                    .map_or_else(|| steer.content.clone(), |f| f.content.clone()),
                has_files: label.files.is_some(),
                file_refs: label
                    .files
                    .as_ref()
                    .map(|f| f.file_refs.clone())
                    .unwrap_or_default(),
                mode: "auto".to_owned(),
                turn_id: label.turn_id.clone(),
                spoken: label.spoken,
                output_mode: label.output_mode.clone(),
                workspace_id: label.workspace_id.clone(),
                notify: label.notify,
                source: if label.source.is_empty() {
                    "api".to_owned()
                } else {
                    label.source.clone()
                },
            };
            // Said to run next only once it is first.
            let mut first = steer.first;
            // The row is queued first and the stored message hidden after:
            // a failure in between leaves it in the conversation, not lost.
            let row = {
                let _edits = self.queue_edits.lock().await;
                if self.stops(sid, owner) != stops {
                    break;
                }
                match store.add_at(&new, label.sent_at).await {
                    Ok(row) => {
                        self.shifted(sid, owner, row.position);
                        // Stop & send: it runs before the owner's other messages.
                        if first
                            && let Err(err) = store
                                .reorder(sid, owner, std::slice::from_ref(&row.id))
                                .await
                        {
                            first = false;
                            tracing::warn!(%err, session_id = sid, "A Stop & send steer stays in its place");
                        }
                        row
                    }
                    Err(err) => {
                        tracing::error!(%err, session_id = sid, "Unread steer not queued again; it stays in the conversation");
                        continue;
                    }
                }
            };
            let stopped = self.stops(sid, owner) != stops;
            let hidden = if stopped {
                Ok(false)
            } else {
                self.store.take_out_message(sid, &label.message_id).await
            };
            if !matches!(hidden, Ok(true)) {
                if let Err(err) = &hidden {
                    tracing::warn!(%err, session_id = sid, "Unread steer left in the conversation");
                }
                // Not run twice: the queued copy goes, and its place with it.
                if let Err(err) = store.cancel(&row.id, owner).await {
                    tracing::error!(%err, session_id = sid, followup_id = %row.id, "A steer queued again could not be taken out");
                }
                self.untask(sid, owner);
                if stopped {
                    break;
                }
                continue;
            }
            let mut payload = json!({"agentId": agent_id, "stage": "returned",
                "messageId": label.message_id, "followupId": row.id});
            if first {
                payload["first"] = json!(true);
            }
            if let Some(t) = &label.turn_id {
                payload["turnId"] = json!(t);
            }
            self.publish("chat.steering", "rootAgent", owner, sid, payload);
            put_back = true;
        }
        if put_back {
            self.publish_queue(sid, owner).await;
        }
    }

    /// A promotion of the owner's row starts (`true`) or has settled.
    fn promoting(&self, sid: &str, owner: &str, starts: bool) {
        let mut marks = self.marks();
        let m = marks.entry((sid.to_owned(), owner.to_owned())).or_default();
        m.promoting = if starts {
            m.promoting + 1
        } else {
            m.promoting.saturating_sub(1)
        };
    }

    fn is_promoting(&self, sid: &str, owner: &str) -> bool {
        self.marks()
            .get(&(sid.to_owned(), owner.to_owned()))
            .is_some_and(|m| m.promoting > 0)
    }

    /// `/stop`s of the owner in the session so far.
    fn stops(&self, sid: &str, owner: &str) -> u64 {
        self.marks()
            .get(&(sid.to_owned(), owner.to_owned()))
            .map_or(0, |m| m.stops)
    }

    /// A row put back was taken out again: no task for it.
    fn untask(&self, sid: &str, owner: &str) {
        if let Some(m) = self.marks().get_mut(&(sid.to_owned(), owner.to_owned())) {
            m.untasked = m.untasked.saturating_sub(1);
        }
    }

    /// A row went in at `position` and the rows from there moved one place
    /// down: the marks of the session move with them, and the owner's row
    /// waits for a task.
    fn shifted(&self, sid: &str, owner: &str, position: i64) {
        let mut marks = self.marks();
        for ((s, _), m) in marks.iter_mut() {
            if s == sid {
                if m.added >= position {
                    m.added += 1;
                }
                if m.fence >= position {
                    m.fence += 1;
                }
            }
        }
        let m = marks.entry((sid.to_owned(), owner.to_owned())).or_default();
        m.added = m.added.max(position);
        m.untasked += 1;
    }

    /// The session's rows put back without a task, now the caller's: one
    /// owner per row. A caller of [`UnreadSteers::Requeued`] takes them once
    /// its turn ended and hands them to [`Self::run_put_back`].
    #[must_use]
    pub fn take_untasked(&self, sid: &str) -> Vec<String> {
        let mut out = Vec::new();
        for ((s, owner), m) in self.marks().iter_mut() {
            if s == sid {
                out.extend(std::iter::repeat_n(
                    owner.clone(),
                    std::mem::take(&mut m.untasked),
                ));
            }
        }
        out
    }

    /// The lock of [`Self::queue_told`]; those nobody holds are forgotten.
    fn told(&self, sid: &str, owner: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .queue_told
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, l| Arc::strong_count(l) > 1);
        Arc::clone(locks.entry((sid.into(), owner.into())).or_default())
    }

    /// `chat.queue.updated`: the owner's kept messages of the session, in
    /// order. Best effort.
    async fn publish_queue(&self, sid: &str, owner: &str) {
        let Some(store) = &self.followups else {
            return;
        };
        let told = self.told(sid, owner);
        let _told = told.lock().await;
        match store.list(sid, owner).await {
            Ok(rows) => {
                let items: Vec<Value> = rows.iter().map(followups::Followup::to_json).collect();
                self.publish(
                    "chat.queue.updated",
                    "rootAgent",
                    owner,
                    sid,
                    json!({"sessionId": sid, "items": items}),
                );
            }
            Err(err) => tracing::warn!(%err, session_id = sid, "Queued messages not listed"),
        }
    }

    fn marks(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), QueueMarks>> {
        self.queue_marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A kept row's position, noted before its place is reserved.
    fn note_kept(&self, sid: &str, owner: &str, position: i64) {
        let mut marks = self.marks();
        let m = marks.entry((sid.to_owned(), owner.to_owned())).or_default();
        m.added = m.added.max(position);
    }

    /// Rows up to this position are being cancelled by a `/stop`.
    fn queue_fence(&self, sid: &str, owner: &str) -> i64 {
        self.marks()
            .get(&(sid.to_owned(), owner.to_owned()))
            .map_or(0, |m| m.fence)
    }

    /// The client waiting for a kept message's turn hears that it ended
    /// unrun: `chat.error` with `cancelled: true`, its turn and its id.
    fn answer_cancelled(&self, row: &followups::Followup, why: &str) {
        let mut payload = json!({"error": why, "cancelled": true, "followupId": row.id});
        if let Some(t) = &row.turn_id {
            payload["turnId"] = json!(t);
        }
        self.publish(
            "chat.error",
            "rootAgent",
            &row.owner_id,
            &row.session_id,
            payload,
        );
    }

    /// Steer a claimed queued message into the running root turn now; it
    /// went out, or it is put back and the reason returned.
    async fn promote_queued(
        &self,
        store: &dyn FollowupStore,
        conn: &ChatConnection,
        sid: &str,
        row: &followups::Followup,
        stops: Option<u64>,
    ) -> Result<Option<String>, String> {
        let owner = conn.user_id.as_str();
        let why = if row.has_files && row.file_refs.is_empty() {
            "A message with uploads is never steered; it runs as its own turn.".to_owned()
        } else if row.content.trim_start().starts_with('/') {
            "A command is never a steer.".to_owned()
        } else {
            let steer = self
                .steer_root_as(
                    sid,
                    owner,
                    &row.content,
                    SteerFrom {
                        turn_id: row.turn_id.as_deref(),
                        source: &row.source,
                        sent_at: Some(row.created_at),
                        spoken: row.spoken,
                        output_mode: row.output_mode.as_deref(),
                        workspace_id: row.workspace_id.as_deref(),
                        requeue: true,
                        notify: row.notify,
                        files: &row.file_refs,
                    },
                )
                .await;
            if steer.steered {
                // The echo first: a put-back (`returned`) must come after it.
                // `promoted`: its own tab moves the queued card into the turn.
                let mut payload = json!({"role": "user", "content": row.content, "injected": true, "promoted": true});
                if row.spoken {
                    payload["spoken"] = json!(true);
                }
                if let Some(id) = &steer.message_id {
                    payload["messageId"] = json!(id);
                }
                if let Some(t) = &row.turn_id {
                    payload["turnId"] = json!(t);
                }
                self.publish(
                    "chat.message",
                    format!("steer:{}", conn.connection_id),
                    owner,
                    sid,
                    payload,
                );
                if let Err(err) = store.dispatched(&row.id).await {
                    tracing::warn!(%err, session_id = sid, "Promoted message not marked as sent");
                }
                return Ok(steer.reason);
            }
            steer
                .reason
                .unwrap_or_else(|| "No turn is running to steer.".into())
        };
        match stops {
            Some(stops) => {
                self.put_back_parked(store, sid, owner, &row.id, stops)
                    .await;
            }
            None => {
                if let Err(err) = store.unclaim(&row.id).await {
                    tracing::warn!(%err, session_id = sid, "Promoted message not put back");
                }
            }
        }
        Err(why)
    }

    /// Park a message for the owner's starting turn, after those parked
    /// before it.
    fn park(&self, sid: &str, owner: &str) -> ParkedRow {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let token = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let key = (sid.to_owned(), owner.to_owned());
        self.parked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key.clone())
            .or_default()
            .push(token);
        ParkedRow {
            parked: Arc::clone(&self.parked),
            key,
            token,
        }
    }

    /// Are messages of the owner parked for the session's starting turn?
    fn parked_ahead(&self, sid: &str, owner: &str) -> bool {
        self.parked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&(sid.to_owned(), owner.to_owned()))
    }

    /// Is `token` the first of the owner's parked messages?
    fn parked_first(&self, sid: &str, owner: &str, token: u64) -> bool {
        self.parked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(sid.to_owned(), owner.to_owned()))
            .and_then(|rows| rows.first())
            .is_some_and(|first| *first == token)
    }

    /// Does a root of the owner run in the session?
    fn owner_root_runs(&self, sid: &str, owner: &str) -> bool {
        self.runner
            .manager
            .get_by_session(sid)
            .into_iter()
            .any(|a| {
                let c = a.context();
                a.status() == AgentStatus::Running
                    && c.root
                    && !c.companion_briefing
                    && c.user_id == owner
            })
    }

    /// A promotion of the owner's starts; it ends when the mark drops.
    fn promoting_mark(&self, sid: &str, owner: &str) -> PromotingMark {
        self.promoting(sid, owner, true);
        PromotingMark {
            marks: Arc::clone(&self.queue_marks),
            changed: Arc::clone(&self.queue_changed),
            key: (sid.to_owned(), owner.to_owned()),
            notify: true,
        }
    }

    /// Wait, in 50 ms steps until `deadline`, until the owner's root of the
    /// parked turn runs and `wait` is the first parked message.
    async fn wait_turn_runs(
        &self,
        sid: &str,
        owner: &str,
        wait: ParkedWait,
        deadline: tokio::time::Instant,
    ) -> Waited {
        const STEP: Duration = Duration::from_millis(50);
        loop {
            if self.stops(sid, owner) != wait.stops {
                return Waited::Stopped;
            }
            if self.turns.joinable_turn(sid).map(|(t, _)| t) != Some(wait.turn)
                || tokio::time::Instant::now() > deadline
            {
                return Waited::Gone;
            }
            if self.parked_first(sid, owner, wait.token) && self.owner_root_runs(sid, owner) {
                return Waited::Runs;
            }
            tokio::time::sleep(STEP).await;
        }
    }

    /// Put a claimed parked row back, held against a `/stop`'s cancel (it
    /// takes this lock): one stopped since it was parked is cancelled where
    /// it is, never pending again, and one put back before a stop is found
    /// pending by that stop's cancel.
    async fn put_back_parked(
        &self,
        store: &dyn FollowupStore,
        sid: &str,
        owner: &str,
        row_id: &str,
        stops: u64,
    ) {
        let _edits = self.queue_edits.lock().await;
        if self.stops(sid, owner) == stops {
            if let Err(err) = store.unclaim(row_id).await {
                tracing::warn!(%err, session_id = sid, "A parked message was not put back");
            }
        } else {
            self.cancel_stopped(store, owner, row_id).await;
        }
    }

    /// A parked row a `/stop` reached while it was being taken: cancelled
    /// in one write, claimed or put back, as the stop's own cancel does.
    async fn cancel_stopped(&self, store: &dyn FollowupStore, owner: &str, row_id: &str) {
        let row = match store.cancel_claimed(row_id).await {
            Ok(Some(row)) => Some(row),
            Ok(None) => match store.cancel(row_id, owner).await {
                Ok((_, row)) => row,
                Err(err) => {
                    tracing::warn!(%err, "A stopped parked message was not cancelled");
                    None
                }
            },
            Err(err) => {
                tracing::warn!(%err, "A stopped parked message was not cancelled");
                None
            }
        };
        if let Some(row) = row {
            self.answer_cancelled(&row, "Dropped by /stop before it ran");
        }
    }

    /// S5 point 5: a message kept while its owner's turn was reserved but
    /// had no running agent joins that turn as a steer once its root runs,
    /// as a `chat.queue.promote` would, after the messages parked before it.
    /// It runs as its own message instead when that turn's root ends first,
    /// another turn runs, or it takes too long. If the running root refuses
    /// it, the sender is told why (`unparked`). A row under edit waits for
    /// the edit; a deleted one is not taken; a `/stop` since it was parked
    /// cancels it.
    async fn promote_when_started(
        &self,
        store: &dyn FollowupStore,
        conn: &ChatConnection,
        sid: &str,
        row_id: &str,
        wait: ParkedWait,
        reply: &(dyn Fn(Value) + Sync),
    ) {
        const HELD_STEP: Duration = Duration::from_millis(500);
        let owner = conn.user_id.as_str();
        let deadline = tokio::time::Instant::now() + PARK_LONGEST;
        let same_turn = || self.turns.joinable_turn(sid).map(|(t, _)| t) == Some(wait.turn);
        let stopped = || self.stops(sid, owner) != wait.stops;
        loop {
            match self.wait_turn_runs(sid, owner, wait, deadline).await {
                Waited::Runs => {}
                // A stop since it was parked, perhaps before its position was
                // noted (above that stop's fence): cancelled here all the same.
                Waited::Stopped => {
                    let edits = self.queue_edits.lock().await;
                    match store.cancel(row_id, owner).await {
                        Ok((_, Some(row))) => {
                            self.answer_cancelled(&row, "Dropped by /stop before it ran");
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(%err, session_id = sid, "A stopped parked message was not cancelled");
                        }
                    }
                    drop(edits);
                    self.queue_changed.notify_waiters();
                    self.publish_queue(sid, owner).await;
                    return;
                }
                Waited::Gone => return,
            }
            let mut mark = self.promoting_mark(sid, owner);
            match store.claim_unheld(row_id, owner).await {
                // Taken: the same turn still, and no stop since.
                Ok(Ok(row)) => {
                    if stopped() {
                        self.cancel_stopped(store, owner, &row.id).await;
                    } else if !same_turn() {
                        self.put_back_parked(store, sid, owner, &row.id, wait.stops)
                            .await;
                    } else {
                        let answer = match self
                            .promote_queued(store, conn, sid, &row, Some(wait.stops))
                            .await
                        {
                            // The turn ended as it took it: it may not have been read.
                            Ok(Some(unconfirmed)) => Some(json!({"type": "chat.delivery",
                                "sessionId": sid, "mode": row.mode, "outcome": "steered",
                                "reason": unconfirmed})),
                            // The running root refused it: Stop & send is offered.
                            Err(why)
                                if !stopped()
                                    && same_turn()
                                    && self.owner_root_runs(sid, owner) =>
                            {
                                Some(json!({"type": "chat.delivery",
                                "sessionId": sid, "mode": row.mode, "outcome": "queued",
                                "unparked": true, "reason": why, "followupId": row.id}))
                            }
                            // Joined; or the turn just ended: it runs next, as its own.
                            Ok(None) | Err(_) => None,
                        };
                        if let Some(mut f) = answer {
                            if let Some(t) = &row.turn_id {
                                f["turnId"] = json!(t);
                            }
                            reply(f);
                        }
                    }
                    drop(mark);
                    self.publish_queue(sid, owner).await;
                    return;
                }
                // Under edit: it joins once the edit is saved. Nothing changed.
                Ok(Err(followups::Answer::Done)) => {
                    mark.notify = false;
                    drop(mark);
                    tokio::time::sleep(HELD_STEP).await;
                }
                Ok(Err(_)) => return,
                Err(err) => {
                    tracing::warn!(%err, session_id = sid, "A parked message could not be taken; it runs as its own turn");
                    return;
                }
            }
        }
    }

    /// `chat.queue.edit`: `hold`, `save` (with `content`) or `release`.
    async fn edit_queued(
        &self,
        store: &dyn FollowupStore,
        frame: &Value,
        id: &str,
        owner: &str,
    ) -> Result<followups::Answer, StoreError> {
        let done = match frame.get("action").and_then(Value::as_str) {
            Some("hold") => store.hold(id, owner).await,
            Some("save") => {
                let content = frame.get("content").and_then(Value::as_str);
                store.release(id, owner, content).await
            }
            _ => store.release(id, owner, None).await,
        };
        self.queue_changed.notify_waiters();
        done
    }

    /// Stop & send (S7): the caller's pending row `id` goes to the front and
    /// their running turn stops, so the row runs next. `Ok(Some(why))`: the
    /// running turn is another member's. `Err(None)`: no such pending row.
    async fn stop_and_send(
        &self,
        store: &dyn FollowupStore,
        sid: &str,
        owner: &str,
        id: &str,
    ) -> Result<Option<&'static str>, Option<StoreError>> {
        let rows = store.list(sid, owner).await.map_err(Some)?;
        if !rows
            .iter()
            .any(|r| r.id == id && r.status == followups::FollowupStatus::Pending)
        {
            return Err(None);
        }
        if !store
            .reorder(sid, owner, &[id.to_owned()])
            .await
            .map_err(Some)?
        {
            return Err(None);
        }
        Ok((self.interrupt(sid, owner) == "not_yours")
            .then_some("The running turn is another member's; this message waits its turn."))
    }

    /// Stop & send for a steer the running turn has not read (S4 step 4):
    /// the turn stops, its unread steers go back to the queue as at its end
    /// (S8), and this one runs first. Never automatic: the person asks.
    /// `Err`: why nothing was stopped.
    fn restart_steer(
        &self,
        sid: &str,
        owner: &str,
        turn_id: &str,
    ) -> Result<(), (&'static str, &'static str)> {
        let running: Vec<_> = self
            .runner
            .manager
            .get_by_session(sid)
            .into_iter()
            .filter(|a| {
                let c = a.context();
                a.status() == AgentStatus::Running && c.root && !c.companion_briefing
            })
            .collect();
        if running.is_empty() {
            return Err(("missing", "No turn is running in this session."));
        }
        let Some((agent, steering)) = running
            .iter()
            .filter(|a| a.context().user_id == owner)
            .find_map(|a| self.runner.steering(&a.id()).map(|s| (a, s)))
        else {
            return Err((
                "refused",
                "The running turn is another member's; this message waits its turn.",
            ));
        };
        let id = agent.id();
        let stops = || {
            self.send_stops
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        // Known before the mark: a turn that ends in between still puts
        // its unread steers back, the marked one first.
        let inserted = stops().insert(id.clone());
        let refused = match steering.send_first(owner, turn_id) {
            Ok(_) => None,
            Err(crate::steering::SendFirst::Stopping) => Some((
                "refused",
                "The turn is already stopping for another of your messages; this one goes back to the queue after it.",
            )),
            Err(crate::steering::SendFirst::Handed) => Some((
                "missing",
                "The agent has this message already; it reads it when its current step ends.",
            )),
            Err(crate::steering::SendFirst::NotHere) => Some((
                "missing",
                "The agent has read this message already, or it is not in the running turn.",
            )),
        };
        if let Some(why) = refused {
            // Only its own: an earlier Stop & send still stops this turn.
            if inserted {
                stops().remove(&id);
            }
            return Err(why);
        }
        // This turn only: one that ended meanwhile is not stopped, nor the
        // next one.
        if agent.status() == AgentStatus::Running {
            self.runner.manager.stop(&id, true, Some(owner));
        }
        Ok(())
    }

    /// `chat.queue.list` / `edit` / `cancel` / `reorder` / `promote` (S6):
    /// the caller's own kept messages of a session they may use. Answers
    /// `chat.queue.result` with `result` `done | dispatched | missing`, or
    /// `refused` with a reason for a promotion that did not steer.
    #[allow(clippy::too_many_lines)] // one arm per queue operation
    pub async fn chat_queue(
        &self,
        conn: &ChatConnection,
        frame: &Value,
        reply: &(dyn Fn(Value) + Sync),
    ) {
        let field = |k: &str| frame.get(k).and_then(Value::as_str).unwrap_or_default();
        let (kind, sid, id) = (field("type"), field("sessionId"), field("id"));
        let owner = conn.user_id.as_str();
        let answer = |result: &str, reason: Option<&str>| {
            let mut f = json!({"type": "chat.queue.result", "op": kind, "sessionId": sid, "result": result});
            if !id.is_empty() {
                f["id"] = json!(id);
            }
            if let Some(t) = frame.get("turnId").filter(|_| kind == "chat.steer.restart") {
                f["turnId"] = t.clone();
            }
            if let Some(r) = reason {
                f["reason"] = json!(r);
            }
            if let Some(r) = frame.get("requestId") {
                f["requestId"] = r.clone();
            }
            f
        };
        if let Some(refused) = self.access_error(sid, owner).await {
            reply(
                json!({"type": "error", "code": "SESSION_NOT_FOUND", "message": refused, "sessionId": sid}),
            );
            return;
        }
        let Some(store) = &self.followups else {
            reply(answer(
                "missing",
                Some("Queued messages are not kept on this server."),
            ));
            return;
        };
        let failed = |err: StoreError| {
            tracing::warn!(%err, session_id = sid, op = kind, "Queue operation failed");
            answer("missing", Some("The queue could not be read."))
        };
        let out = match kind {
            "chat.queue.list" => {
                let told = self.told(sid, owner);
                let _told = told.lock().await;
                match store.list(sid, owner).await {
                    Ok(rows) => {
                        let mut f = answer("done", None);
                        f["items"] =
                            Value::Array(rows.iter().map(followups::Followup::to_json).collect());
                        reply(f);
                        return;
                    }
                    Err(err) => failed(err),
                }
            }
            "chat.queue.edit" => match self.edit_queued(store.as_ref(), frame, id, owner).await {
                Ok(a) => answer(a.as_str(), None),
                Err(err) => failed(err),
            },
            "chat.queue.cancel" => match store.cancel(id, owner).await {
                Ok((a, row)) => {
                    if let Some(row) = row {
                        self.answer_cancelled(&row, "Cancelled before it ran");
                    }
                    self.queue_changed.notify_waiters();
                    answer(a.as_str(), None)
                }
                Err(err) => failed(err),
            },
            "chat.queue.reorder" => {
                let ids: Vec<String> =
                    serde_json::from_value(frame["ids"].clone()).unwrap_or_default();
                match store.reorder(sid, owner, &ids).await {
                    Ok(true) => answer("done", None),
                    Ok(false) => answer("missing", None),
                    Err(err) => failed(err),
                }
            }
            "chat.queue.promote" if frame.get("restart") == Some(&json!(true)) => {
                match self.stop_and_send(store.as_ref(), sid, owner, id).await {
                    Ok(why) => answer(if why.is_some() { "refused" } else { "done" }, why),
                    Err(err) => err.map_or_else(|| answer("missing", None), failed),
                }
            }
            "chat.queue.promote" => {
                // Settled when dropped: a row put back is pending again for its place.
                let _mark = self.promoting_mark(sid, owner);
                match store.claim(id, owner).await {
                    Ok(Ok(row)) => {
                        match self
                            .promote_queued(store.as_ref(), conn, sid, &row, None)
                            .await
                        {
                            Ok(_) => answer("done", None),
                            Err(why) => answer("refused", Some(&why)),
                        }
                    }
                    Ok(Err(a)) => answer(a.as_str(), None),
                    Err(err) => failed(err),
                }
            }
            "chat.steer.restart" => match self.restart_steer(sid, owner, field("turnId")) {
                Ok(()) => answer("done", None),
                Err((result, why)) => answer(result, Some(why)),
            },
            _ => answer("missing", Some("Unknown queue operation.")),
        };
        reply(out);
        if kind != "chat.queue.list" {
            self.publish_queue(sid, owner).await;
        }
    }

    /// `publishSessionStats`: the session's usage after a turn. Best effort.
    pub async fn publish_session_stats(&self, user_id: &str, session_id: &str) {
        match self.store.session_stats(session_id).await {
            Ok(s) => {
                let mut payload = json!({
                    "totalTokens": s.input_tokens + s.output_tokens,
                    "inputTokens": s.input_tokens,
                    "outputTokens": s.output_tokens,
                    "totalCostUsd": js_number(s.total_cost),
                    "requestCount": s.request_count,
                });
                let fill = self
                    .context_fills
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(session_id)
                    .copied();
                if let Some((tokens, window)) = fill {
                    payload["contextTokens"] = json!(tokens);
                    if let Some(w) = window {
                        payload["contextWindow"] = json!(w);
                    }
                }
                self.publish("session.stats", "rootAgent", user_id, session_id, payload);
            }
            Err(err) => tracing::debug!(%err, session_id, "session stats publish skipped"),
        }
    }

    /// `allowInterject`: at most 5 side questions per session per 10 s.
    fn allow_interject(&self, session_id: &str) -> bool {
        let now = Instant::now();
        let mut hits = self
            .interjects
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let lapsed = |t: &Instant| now.duration_since(*t) >= INTERJECT_WINDOW;
        if hits.len() > 256 {
            hits.retain(|_, h| h.last().is_some_and(|t| !lapsed(t)));
        }
        let history = hits.entry(session_id.to_owned()).or_default();
        history.retain(|t| !lapsed(t));
        if history.len() >= INTERJECT_MAX {
            return false;
        }
        history.push(now);
        true
    }

    /// `/btw`: a side question only the asking connection sees, kept out of
    /// the conversation. Refusals arrive as the answer too.
    pub async fn chat_aside(
        &self,
        conn: &ChatConnection,
        session_id: &str,
        question: &str,
        reply: &(dyn Fn(Value) + Sync),
    ) {
        let answer = if !self.allow_interject(session_id) {
            format!(
                "Too many side questions ({INTERJECT_MAX} per {}s). Try again shortly.",
                INTERJECT_WINDOW.as_secs()
            )
        } else if let Some(refused) = self.access_error(session_id, &conn.user_id).await {
            refused.to_owned()
        } else if let Some(side) = &self.side {
            match side.aside(session_id, &conn.user_id, question).await {
                Ok(t) | Err(t) => t,
            }
        } else {
            "Side questions are not configured.".to_owned()
        };
        reply(json!({"type": "chat.aside", "sessionId": session_id,
            "question": question, "answer": answer}));
    }

    /// `handleChatInterject`: a side question beside the running turn,
    /// published as a `chat.message` with `sideChannel`.
    pub async fn chat_interject(
        &self,
        conn: &ChatConnection,
        session_id: &str,
        content: &str,
        reply: &(dyn Fn(Value) + Sync),
    ) {
        if !self.allow_interject(session_id) {
            reply(
                json!({"type": "error", "code": "INTERJECT_RATE_LIMITED", "message": format!(
                    "Interject rate limit hit ({INTERJECT_MAX} per {}s). Slow down.", INTERJECT_WINDOW.as_secs()
                )}),
            );
            return;
        }
        if let Some(refused) = self.access_error(session_id, &conn.user_id).await {
            reply(json!({"type": "error", "code": "SESSION_NOT_FOUND", "message": refused}));
            return;
        }
        let Some(side) = &self.side else {
            reply(
                json!({"type": "error", "code": "INTERJECT_ERROR", "message": "Side questions are not configured."}),
            );
            return;
        };
        let persona = side.persona(&conn.user_id).await;
        let text = match side.answer(session_id, &conn.user_id, content).await {
            Ok(t) | Err(t) => t,
        };
        let payload = json!({"role": "assistant", "content": format!("{persona} — side question: {text}"), "sideChannel": true});
        self.publish(
            "chat.message",
            format!("interject:{}", conn.connection_id),
            &conn.user_id,
            session_id,
            payload,
        );
    }
}

/// `withMessageVisibility`: a private turn's row stays out of the chat.
fn hide(metadata: &mut Value, hidden: bool) {
    if hidden {
        metadata["visibility"] = json!("internal");
    }
}

fn hidden_meta(hidden: bool) -> Value {
    let mut m = json!({});
    hide(&mut m, hidden);
    m
}

/// A turn that runs as its owner's with a message nobody typed: a schedule's,
/// or the one a mention in a remote room stands for.
fn not_typed(opts: &MessageOptions) -> bool {
    opts.internal.hook_id.is_some() || opts.channel.as_deref() == Some("remote-room")
}

/// The metadata of rows stored outside a turn's own user row: says when nobody
/// typed the message (`automated`), also a monitor's.
fn sent_meta(opts: &MessageOptions) -> Value {
    let mut meta = if not_typed(opts) || turn_channel_trigger(opts).1 == "monitor" {
        json!({"automated": true})
    } else {
        json!({})
    };
    mark_guest(&mut meta, opts);
    meta
}

/// Says on a message's row that a guest wrote it.
fn mark_guest(meta: &mut Value, opts: &MessageOptions) {
    if let Some(guest) = &opts.guest {
        meta["trigger"] = json!("guest");
        meta["guest"] = json!({"messageId": guest.message_id, "name": guest.name});
    }
}

/// A message that waited in the queue was sent before its row is stored.
fn record_sent_at(meta: &mut Value, at: Option<chrono::DateTime<chrono::Utc>>) {
    if let Some(at) = at {
        meta["sentAt"] = json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
}

fn row(
    session_id: &str,
    role: &'static str,
    content: &str,
    agent_id: Option<&str>,
    metadata: Value,
) -> NewMessage {
    NewMessage {
        session_id: session_id.to_owned(),
        role,
        content: content.to_owned(),
        agent_id: agent_id.map(str::to_owned),
        metadata,
    }
}

impl<F: RootAgentFactory + 'static> AgentService<F> {
    /// `/stop` for the owner's queue, without waiting: their waiting turns
    /// are dropped now, and the messages kept until now are cancelled in the
    /// background, each answered with `chat.error` (`cancelled: true`) and
    /// its turn id. Until then no turn claims them, so a message sent during
    /// the stop runs and a stopped one does not. Returns the dropped turns.
    pub fn stop_queued(self: &Arc<Self>, sid: &str, owner: &str) -> usize {
        let fence = {
            let mut marks = self.marks();
            let m = marks.entry((sid.to_owned(), owner.to_owned())).or_default();
            m.fence = m.added;
            m.stops += 1;
            m.fence
        };
        let dropped = self.turns.cancel_queued(sid, Some(owner), None);
        let Some(store) = self.followups.clone().filter(|_| fence > 0) else {
            return dropped;
        };
        let (this, sid, owner) = (Arc::clone(self), sid.to_owned(), owner.to_owned());
        tokio::spawn(async move {
            // After a put-back that was under way: its shift moved the fence.
            let _edits = this.queue_edits.lock().await;
            let fence = this
                .marks()
                .get(&(sid.clone(), owner.clone()))
                .map_or(fence, |m| m.fence);
            let rows = match store.cancel_pending(&sid, &owner, fence).await {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::warn!(%err, session_id = %sid, "Kept messages not cancelled by stop");
                    return;
                }
            };
            for row in &rows {
                this.answer_cancelled(row, "Dropped by /stop before it ran");
            }
            this.queue_changed.notify_waiters();
            if !rows.is_empty() {
                this.publish_queue(&sid, &owner).await;
            }
        });
        dropped
    }

    /// After a restart (one process only: another may still be running
    /// these): a message that was running is marked `interrupted` and listed,
    /// never replayed; the waiting ones run again, each session's in order.
    /// Returns how many were queued again.
    pub async fn restore_followups(self: &Arc<Self>) -> usize {
        let Some(store) = self.followups.clone() else {
            return 0;
        };
        let recovered = match store.recover().await {
            Ok(r) => r,
            Err(err) => {
                tracing::error!(%err, "Queued messages not recovered; they stay listed");
                return 0;
            }
        };
        if recovered.interrupted > 0 {
            tracing::warn!(
                interrupted = recovered.interrupted,
                "Messages that were running at shutdown are marked interrupted; they are not run again"
            );
        }
        let count = recovered.pending.len();
        for row in recovered.pending {
            self.note_kept(&row.session_id, &row.owner_id, row.position);
            // Places taken now, in order; each runs when its turn comes.
            let place = self.turns.reserve(
                &row.session_id,
                TurnOptions {
                    owner: Some(row.owner_id.clone()),
                    ..TurnOptions::default()
                },
            );
            let (this, store) = (Arc::clone(self), Arc::clone(&store));
            tokio::spawn(async move {
                if let Err(cancelled) =
                    Box::pin(this.run_followup(&*store, &row.session_id, &row.owner_id, place))
                        .await
                {
                    tracing::info!(session_id = %row.session_id, reason = %cancelled.reason, "Restored message dropped by stop");
                }
            });
        }
        if count > 0 {
            tracing::info!(count, "Queued messages restored after restart");
        }
        count
    }
}

/// How a turn ended, on its `agent.run` span.
fn turn_ended(span: &tracing::Span, ran: &Result<MessageResult, TurnError>) {
    if let Ok(r) = ran {
        let outcome = r.outcome.map_or("none", TurnOutcome::as_str);
        octipus_core::telemetry::record_outcome(span, outcome);
    } else {
        octipus_core::telemetry::record_outcome(span, "error");
        octipus_core::telemetry::fail(span, "TurnError");
    }
}

/// A turn's channel and trigger, as `run_turn` and its `agent.run` span read
/// them. An internal turn is never the owner's, whatever channel it names.
fn turn_channel_trigger(opts: &MessageOptions) -> (&str, &'static str) {
    let channel = opts.channel.as_deref().unwrap_or("api");
    let internal = opts.internal.hidden() || opts.internal.before_start.is_some();
    let trigger = match (opts.group_context.is_some(), channel) {
        (true, _) => "room",
        (false, "monitor") => "monitor",
        (false, _) if internal => "monitor",
        (false, _) => "user",
    };
    (channel, trigger)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_for_an_ending_turn_runs_once() {
        // Nobody read it: it comes back out and runs as its own turn.
        let steering = Steering::default();
        let unread = hand_over(&steering, Message::user("go"), || true);
        assert_eq!((unread.steered, unread.running), (false, false));
        assert!(steering.drain().is_empty());
        // The turn read it and then ended: said, and not sent again.
        let read = hand_over(&steering, Message::user("go"), || {
            assert_eq!(steering.drain().len(), 1);
            true
        });
        assert_eq!((read.steered, read.running), (true, false));
        assert_eq!(read.reason.as_deref(), Some(STEER_UNCONFIRMED));
        let live = hand_over(&steering, Message::user("go"), || false);
        assert!(live.steered && live.running && live.reason.is_none());
    }

    #[test]
    fn helpers_match_node() {
        assert!(is_session_control_message("  /stop"));
        assert!(is_session_control_message("/Help me"));
        assert!(!is_session_control_message("/stopper"));
        assert!(!is_session_control_message("stop"));
        assert_eq!(append_sources("a", &[]), "a");
        assert_eq!(
            append_sources("a", &["x".into(), "y".into()]),
            "a\n\n_Sources: x, y_"
        );
        assert_eq!(
            session_token_budget(&json!({"tokenBudget": 0}), 9),
            (0, true)
        );
        assert_eq!(
            session_token_budget(&json!({"tokenBudget": -1}), 9),
            (9, false)
        );
        assert_eq!(
            session_token_budget(&json!({"tokenBudget": "5"}), 9),
            (9, false)
        );
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(999), "999");
        assert!(session_budget_message(10, 1000, true).contains("(10 / 1,000 tokens)"));
    }
}
