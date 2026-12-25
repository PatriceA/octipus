//! Session compaction (src/core/agent/session-compaction.ts): the checkpoint
//! a chat session's history is summarised into between turns
//! ([`SessionCompactor::maybe_compact_session`]) and by `/compact`
//! ([`SessionCompactor::compact_session_command`]).
//!
//! A pass summarises a contiguous prefix of the transcript after the last
//! checkpoint, writes a `compaction_entries` row, then publishes the new
//! `sessions.context.checkpoint` (and `compactionState`, and the rotated
//! native snapshot) only while the session is still in the same clear
//! generation. Failed automatic passes back off; ineffective ones stall
//! until the session has grown.
//!
//! Not ported (docs/handoffs/2f5227f8.md): native compaction of a vendor CLI
//! conversation (`compactCliConversation`), room compaction with a
//! requester (`compactRoom`), on-compaction memory extraction, the
//! `compact:before` hook.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use octipus_models::registry::{ModelConfigRow, ModelRegistry, UsageCall};
use octipus_models::{
    ClassifiedError, Completion, Media, MediaKind, Message, Request, Role, ToolCall,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

use crate::compaction::{
    CheckpointOptions, FileOperations, calculate_total_tokens, create_checkpoint_summary,
    strip_signed_raw,
};
use crate::hub::{Hub, NewEvent};
use crate::model::ChatModel;
use crate::service::generation_of;
use crate::text::{JsRegex, js_len, js_trim};

/// Rows past which an automatic pass runs (3/4 of `CONTEXT_MESSAGE_CAP`).
pub const COMPACTION_MESSAGE_THRESHOLD: usize = 300;
/// Bounds of the token trigger (`compactionTriggerTokens`).
pub const COMPACTION_TRIGGER_MAX_TOKENS: usize = 64_000;
pub const COMPACTION_TRIGGER_MIN_TOKENS: usize = 8_000;
/// Wait after the first failed automatic pass; doubles with each one in a row.
pub const COMPACTION_FAILURE_BACKOFF_MS: f64 = 5.0 * 60_000.0;
/// Longest wait between failed automatic passes.
pub const COMPACTION_FAILURE_BACKOFF_MAX_MS: f64 = 6.0 * 60.0 * 60_000.0;
/// `findContextMessages`' backstop.
const CONTEXT_MESSAGE_CAP: i64 = 400;
/// `NATIVE_SNAPSHOT_MAX_CHARS`.
const NATIVE_SNAPSHOT_MAX_CHARS: usize = 1_000_000;
/// `MIN_USABLE_CONTEXT_WINDOW`.
const MIN_USABLE_CONTEXT_WINDOW: i32 = 1_000;
const CHECKPOINT_PREFIX: &str = "[Conversation checkpoint]";
/// `CHILD_CLI_SESSION_KEY_PREFIXES`: `<adapter>::` for every resumable adapter.
const CHILD_CLI_SESSION_KEY_PREFIXES: [&str; 6] = [
    "Claude Code::",
    "Codex CLI::",
    "Muse Code::",
    "Grok Build::",
    "Antigravity::",
    "Copilot::",
];

pub const NOT_COMPACTED: &str = "Session was not compacted: no summarizable history, an empty summary, or the session changed. Recent messages are preserved.";
pub const COMPACTED: &str =
    "Session compacted. Older messages summarized, recent messages preserved.";
const ROOM_NEEDS_REQUESTER: &str =
    "Room compaction needs the requester of the turn that triggered it";

/// `config.compaction`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionConfig {
    pub min_savings_ratio: f64,
    pub growth_multiplier: f64,
    pub hard_ceiling: f64,
    /// `agent.contextWindowSize`: the window when no model row gives one.
    pub context_window_size: i32,
}

impl Default for CompactionConfig {
    // ponytail: the schema defaults; a config-file override is not read
    // until the config loader is ported.
    fn default() -> Self {
        Self {
            min_savings_ratio: 0.10,
            growth_multiplier: 2.0,
            hard_ceiling: 1_000_000.0,
            context_window_size: 32_000,
        }
    }
}

/// `compactionTriggerTokens`: the token count at which an automatic pass
/// runs for a model with this context window.
#[must_use]
pub fn compaction_trigger_tokens(context_window: usize) -> usize {
    (context_window / 2).clamp(COMPACTION_TRIGGER_MIN_TOKENS, COMPACTION_TRIGGER_MAX_TOKENS)
}

/// `usableContextWindow`.
#[must_use]
pub fn usable_context_window(model_window: Option<i32>, fallback: i32) -> i32 {
    model_window
        .filter(|w| *w >= MIN_USABLE_CONTEXT_WINDOW)
        .unwrap_or(fallback)
}

/// JavaScript truthiness of a JSON value (`undefined` is `None`).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn parse_ms(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.timestamp_millis())
}

#[allow(clippy::cast_precision_loss)] // epoch milliseconds fit a JavaScript number
fn now_ms() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A JavaScript number as JSON: an integral value stays an integer.
#[allow(clippy::cast_possible_truncation)]
fn js_num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// `compactionRetryAt`: when an automatic pass may run again after the
/// state's failed ones (epoch ms), or `None` when the last pass did not fail.
#[must_use]
pub fn compaction_retry_at(state: Option<&Value>) -> Option<f64> {
    let state = state?;
    if !truthy(state.get("lastFailedAt")) || !truthy(state.get("failedPasses")) {
        return None;
    }
    let passes = state.get("failedPasses").and_then(Value::as_f64)?;
    let wait = (COMPACTION_FAILURE_BACKOFF_MS * 2f64.powf(passes - 1.0))
        .min(COMPACTION_FAILURE_BACKOFF_MAX_MS);
    #[allow(clippy::cast_precision_loss)]
    let at = parse_ms(state.get("lastFailedAt")?.as_str()?)? as f64;
    Some(at + wait)
}

/// `CompactionDecision`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompactionDecision {
    /// `first-pass`, `growth-threshold`, `hard-ceiling` or `no-prior-stall`.
    Allow(&'static str),
    StalledAwaitingGrowth {
        next_eligible_tokens: f64,
    },
    FailedBackingOff {
        retry_at: f64,
    },
}

/// `decideCompaction`: should the next pass run?
#[must_use]
pub fn decide_compaction(
    current_tokens: usize,
    state: Option<&Value>,
    config: &CompactionConfig,
    now: f64,
) -> CompactionDecision {
    if let Some(retry_at) = compaction_retry_at(state)
        && now < retry_at
    {
        return CompactionDecision::FailedBackingOff { retry_at };
    }
    let Some(state) = state
        .filter(|s| s.get("lastCompactedAt").is_some() && s.get("lastCompactTokens").is_some())
    else {
        return CompactionDecision::Allow("first-pass");
    };
    if !truthy(state.get("compactionIneffective")) {
        return CompactionDecision::Allow("no-prior-stall");
    }
    #[allow(clippy::cast_precision_loss)]
    let current = current_tokens as f64;
    if current >= config.hard_ceiling {
        return CompactionDecision::Allow("hard-ceiling");
    }
    let last = state
        .get("lastCompactTokens")
        .and_then(Value::as_f64)
        .unwrap_or(f64::NAN);
    let next_eligible_tokens = (last * config.growth_multiplier).ceil();
    if current >= next_eligible_tokens {
        return CompactionDecision::Allow("growth-threshold");
    }
    CompactionDecision::StalledAwaitingGrowth {
        next_eligible_tokens,
    }
}

/// The model a session's history is summarised on (`compactionModel`): the
/// default row, or a local one while the session holds level 3-4 content.
pub struct SummaryModel {
    pub row: ModelConfigRow,
    /// The row's chat model (an API provider, or a CLI behind the API crate's
    /// keyed provider).
    pub complete: CompleteFn,
}

/// One completion of a [`SummaryModel`].
pub type CompleteFn =
    Arc<dyn Fn(Request) -> BoxFuture<'static, Result<Completion, ClassifiedError>> + Send + Sync>;

impl SummaryModel {
    /// The summary model `row` served by `model`.
    pub fn of<M: ChatModel + 'static>(row: ModelConfigRow, model: M) -> Self {
        let model = Arc::new(model);
        Self {
            row,
            complete: Arc::new(move |req| {
                let model = Arc::clone(&model);
                Box::pin(async move { model.complete(&req).await })
            }),
        }
    }
}

/// Where the summary model comes from (the registry, the vault and the
/// protection routing live in the API crate).
pub trait SummaryModels: Send + Sync {
    /// `compactionModel(sessionId)`; `Err` is the error a pass fails with
    /// (`No model configured for session compaction`, a protection refusal).
    fn summary_model<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<SummaryModel, String>>;

    /// `compactCliConversation`: the vendor CLI compacts the session's own
    /// conversation; the message to show.
    fn compact_cli<'a>(
        &'a self,
        _session_id: &'a str,
        _requester: &'a str,
        _instructions: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async {
            Err("Native CLI compaction is not available on this server yet; the existing session was retained.".to_owned())
        })
    }
}

/// `MaybeCompactSessionOptions`.
#[derive(Debug, Clone, Default)]
pub struct CompactOptions {
    /// `/compact <instructions>`: bypasses the threshold and stall checks.
    pub user_instructions: Option<String>,
    /// Bypass the anti-thrashing guard (manual `/compact`).
    pub force: bool,
    /// A room: who asked (required for a room).
    pub requester_id: Option<String>,
}

/// Process-local serialisation of maintenance per session
/// (`withSessionConversation`). The root turn holds it too, so a pass never
/// publishes over a turn's snapshot at the same generation, nor the reverse.
static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

pub async fn with_session_conversation<T>(session_id: &str, run: impl Future<Output = T>) -> T {
    let lock = Arc::clone(
        LOCKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(session_id.to_owned())
            .or_default(),
    );
    let out = {
        let _held = lock.lock().await;
        run.await
    };
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    // Ours and the map's: nobody else waits on it.
    if Arc::strong_count(&lock) == 2 {
        locks.remove(session_id);
    }
    out
}

/// The session columns a pass reads (`withNativeConversation` applied).
struct SessionData {
    id: String,
    user_id: String,
    kind: String,
    context: Value,
}

/// One transcript row (`findContextMessages`).
#[derive(Debug, Clone)]
struct HistoryRow {
    id: String,
    role: String,
    content: String,
    metadata: Value,
    /// ISO, milliseconds, `Z` (`createdAt.toISOString()`).
    created_at: String,
}

static GROUP_TRANSCRIPT: LazyLock<JsRegex> = LazyLock::new(|| {
    JsRegex::new(
        r"--- GROUP CHANNEL CONTEXT ([0-9a-f]+):[\s\S]*?--- END GROUP CHANNEL CONTEXT \1 ---",
        "g",
    )
});
static TAKEN_TASKS: LazyLock<JsRegex> = LazyLock::new(|| {
    JsRegex::new(
        r"\[Tasks you took on in this thread\.[\s\S]*?leave the task open\.\]",
        "g",
    )
});
static SPACE_TURN: LazyLock<JsRegex> = LazyLock::new(|| {
    JsRegex::new(
        r"(?:\n\n)?--- SPACE TURN CONTEXT ([0-9a-f]{12}) \(this turn only\) ---[\s\S]*?--- END SPACE TURN CONTEXT \1 ---",
        "g",
    )
});

/// `toContextMessage`: the row with its prompt context (group transcripts
/// and space turn context omitted) as one model message.
fn to_context_message(row: &HistoryRow) -> Message {
    let prompt = row
        .metadata
        .get("promptContext")
        .and_then(Value::as_str)
        .map(|p| {
            let p = GROUP_TRANSCRIPT.replace_all(p, |_| {
                "[channel transcript of that turn omitted]".to_owned()
            });
            let p =
                TAKEN_TASKS.replace_all(&p, |_| "[taken tasks of that turn omitted]".to_owned());
            SPACE_TURN.replace_all(&p, |_| String::new())
        })
        .unwrap_or_default();
    let content = [prompt.as_str(), row.content.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if row.role == "assistant" {
        Message::assistant(content, Vec::new())
    } else {
        let mut message = Message::user(content);
        message.media = stored_media(row.metadata.get("attachments"));
        message
    }
}

/// The files a stored message showed the model itself (`metadata.attachments`):
/// its images, and the PDFs and recordings marked `shown`. As references: the
/// request reads the files.
pub(crate) fn stored_media(attachments: Option<&Value>) -> Vec<Media> {
    attachments
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|a| a["source"] == "user")
        .filter_map(|a| match a["type"].as_str()? {
            "image" => reference(a, MediaKind::Image),
            "audio" if a["shown"] == true => reference(a, MediaKind::Audio),
            "file" if a["shown"] == true => reference(a, MediaKind::Document),
            _ => None,
        })
        .collect()
}

/// `{ path, mimeType, pages }` as media without its bytes.
fn reference(v: &Value, kind: MediaKind) -> Option<Media> {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    Some(Media {
        kind,
        pages: v["pages"].as_u64().and_then(|n| u32::try_from(n).ok()),
        mime_type: text("mimeType")?,
        path: Some(text("path")?),
        data: None,
    })
}

/// `toContextMessage` as Node's `AgentMessage` JSON.
fn context_json(row: &HistoryRow) -> Value {
    let message = to_context_message(row);
    let mut out = json!({
        "sourceMessageId": row.id,
        "role": row.role,
        "content": message.content,
        "timestamp": row.created_at,
    });
    refer_to_media(&mut out, &message.media);
    out
}

/// The files `media` names, on the stored `message`: a later request reads
/// them again. Never their bytes.
pub(crate) fn refer_to_media(message: &mut Value, media: &[Media]) {
    let files: Vec<Value> = media
        .iter()
        .filter(|m| m.path.is_some())
        .map(|m| {
            let kind = match m.kind {
                MediaKind::Image => "image",
                MediaKind::Audio => "audio",
                MediaKind::Document => "document",
            };
            let mut file = json!({ "kind": kind, "path": m.path, "mimeType": m.mime_type });
            if let Some(pages) = m.pages {
                file["pages"] = pages.into();
            }
            file
        })
        .collect();
    if !files.is_empty() {
        message["media"] = files.into();
    }
}

/// What `loadHistory` read: the conversation and the checkpoint it continues.
#[derive(Debug, Default)]
pub struct Loaded {
    pub messages: Vec<Value>,
    pub checkpoint_id: Option<Value>,
}

/// A native snapshot message (Node's `AgentMessage` JSON) for counting and
/// summarising.
pub fn native_message(v: &Value) -> Message {
    let content = match v.get("content") {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => octipus_models::js::stringify(other),
    };
    let calls: Vec<ToolCall> = v
        .get("toolCalls")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|c| ToolCall {
                    id: c
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    name: c
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    arguments: c.get("arguments").cloned().unwrap_or(Value::Null),
                })
                .collect()
        })
        .unwrap_or_default();
    let mut m = match v.get("role").and_then(Value::as_str) {
        Some("assistant") => Message::assistant(content, calls),
        Some("system") => Message::system(content),
        Some("tool") => {
            let mut m = Message::user(content);
            m.role = Role::Tool;
            m
        }
        _ => Message::user(content),
    };
    m.tool_call_id = v
        .get("toolCallId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    m.name = v.get("name").and_then(Value::as_str).map(str::to_owned);
    if m.role == Role::User {
        m.media = v
            .get("media")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|r| match r["kind"].as_str()? {
                "image" => reference(r, MediaKind::Image),
                "audio" => reference(r, MediaKind::Audio),
                "document" => reference(r, MediaKind::Document),
                _ => None,
            })
            .collect();
    }
    m
}

pub(crate) fn native_messages(native: &Value) -> &[Value] {
    native
        .get("messages")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn is_checkpoint_message(m: &Value) -> bool {
    m.get("content")
        .and_then(Value::as_str)
        .is_some_and(|c| c.starts_with(CHECKPOINT_PREFIX))
}

/// `capNativeSnapshot`: past the ceiling the oldest turns go, down to half
/// of it, then leading orphan tool results; what is kept loses its signed
/// reasoning.
pub(crate) fn cap_native_snapshot(mut messages: Vec<Value>) -> Vec<Value> {
    let size = |m: &Value| js_len(&octipus_models::js::stringify(m));
    let mut total: usize = messages.iter().map(size).sum();
    if total <= NATIVE_SNAPSHOT_MAX_CHARS {
        return messages;
    }
    let target = NATIVE_SNAPSHOT_MAX_CHARS / 2;
    let mut start = 0;
    while messages.len() - start > 1 && total > target {
        total -= size(&messages[start]);
        start += 1;
    }
    while messages.len() - start > 1
        && messages[start].get("role").and_then(Value::as_str) == Some("tool")
    {
        start += 1;
    }
    messages.drain(..start);
    strip_signed_json(&mut messages);
    messages
}

/// `stripSignedReasoning` over snapshot messages.
fn strip_signed_json(messages: &mut [Value]) {
    for m in messages {
        let Some(obj) = m.as_object_mut() else {
            continue;
        };
        if obj
            .get_mut("providerRaw")
            .and_then(Value::as_object_mut)
            .is_some_and(strip_signed_raw)
        {
            obj.remove("providerRaw");
        }
    }
}

/// What a finished pass reports.
struct Pass {
    published: bool,
}

/// A summary call billed to the install (`requestType: compaction`).
struct Billed<'a> {
    model: &'a SummaryModel,
    db: &'a PgPool,
    user_id: &'a str,
}

impl ChatModel for Billed<'_> {
    async fn complete(&self, req: &Request) -> Result<Completion, ClassifiedError> {
        let result = (self.model.complete)(req.clone()).await;
        if let Ok(c) = &result {
            let logged = ModelRegistry::new(self.db.clone())
                .log_usage_with_cost(
                    &UsageCall {
                        user_id: self.user_id,
                        model_name: &self.model.row.name,
                        input_tokens: c.usage.input_tokens,
                        output_tokens: c.usage.output_tokens,
                        provider: Some(&self.model.row.provider),
                        lookup_by_model_id: false,
                    },
                    octipus_models::UsageOptions {
                        request_type: Some("compaction".into()),
                        funding: Some(octipus_models::Funding::Install),
                        ..Default::default()
                    },
                )
                .await;
            if let Err(err) = logged {
                tracing::error!(%err, "Usage persistence failed");
            }
        }
        result
    }
}

/// Session compaction on the Node schema.
pub struct SessionCompactor {
    db: PgPool,
    models: Arc<dyn SummaryModels>,
    hub: Option<Arc<Hub>>,
    config: CompactionConfig,
}

impl SessionCompactor {
    #[must_use]
    pub fn new(db: PgPool, models: Arc<dyn SummaryModels>) -> Self {
        Self {
            db,
            models,
            hub: None,
            config: CompactionConfig::default(),
        }
    }

    /// Publish `session.compaction_stalled` on this hub.
    #[must_use]
    pub fn with_hub(mut self, hub: Arc<Hub>) -> Self {
        self.hub = Some(hub);
        self
    }

    #[must_use]
    pub fn with_config(mut self, config: CompactionConfig) -> Self {
        self.config = config;
        self
    }

    /// `readSessionHistory` as the root worker's `loadHistory` reads it:
    /// the native snapshot and the rows after it, else the checkpoint
    /// summary and the rows. Empty for a room or a missing session.
    ///
    /// # Errors
    /// A database failure.
    // ponytail: a room's attributed transcript is not read (rooms stay Node's
    // until the room runtime item).
    pub async fn history(&self, session_id: &str) -> Result<Vec<Message>, String> {
        Ok(self
            .loaded_conversation(session_id)
            .await?
            .messages
            .iter()
            .map(native_message)
            .collect())
    }

    /// `loadHistory`'s conversation as Node's `AgentMessage` JSON: the native
    /// snapshot of this generation and checkpoint plus the rows after its
    /// acknowledged one, else the checkpoint summary plus the rows. The
    /// turn's snapshot starts from it (`AgentWorker.run` saves `messages`).
    ///
    /// # Errors
    /// A database failure.
    pub async fn loaded_conversation(&self, session_id: &str) -> Result<Loaded, String> {
        let Some(s) = self.session(session_id).await? else {
            return Ok(Loaded::default());
        };
        if s.kind == "room" {
            return Ok(Loaded::default());
        }
        let generation = generation_of(&s.context);
        let checkpoint = checkpoint_of(&s.context, &generation).cloned();
        let rows = self
            .context_rows(
                session_id,
                s.context.get("clearedAt").and_then(Value::as_str),
                checkpoint.as_ref().and_then(through_of),
                &generation,
            )
            .await?;
        let entry_id = checkpoint.as_ref().and_then(|c| c.get("entryId")).cloned();
        // The native snapshot continues this checkpoint of this generation.
        let native = s
            .context
            .get("nativeConversation")
            .filter(|n| truthy(Some(n)))
            .filter(|n| {
                n.get("generation").and_then(Value::as_str) == Some(generation.as_str())
                    && n.get("checkpointId") == entry_id.as_ref()
            });
        let messages = match native {
            Some(n) => {
                let ack = n
                    .pointer("/acknowledged/id")
                    .and_then(Value::as_str)
                    .and_then(|a| rows.iter().position(|r| r.id == a));
                native_messages(n)
                    .iter()
                    .cloned()
                    .chain(rows[ack.map_or(0, |i| i + 1)..].iter().map(context_json))
                    .collect()
            }
            None => checkpoint
                .as_ref()
                .and_then(|c| {
                    let summary = c.get("summary").and_then(Value::as_str)?;
                    let at = c.pointer("/through/createdAt").cloned().unwrap_or(Value::Null);
                    Some(json!({"role": "user", "content": format!("{CHECKPOINT_PREFIX}\n{summary}"), "timestamp": at}))
                })
                .into_iter()
                .chain(rows.iter().map(context_json))
                .collect(),
        };
        Ok(Loaded {
            messages,
            checkpoint_id: entry_id,
        })
    }

    /// `compactSessionCommand`: `/compact [focus]` with a session.
    pub async fn compact_session_command(&self, session_id: Option<&str>, args: &str) -> String {
        self.compact_session_command_for(session_id, args, None)
            .await
    }

    /// `compactSessionCommand(sessionId, args, requesterId)`.
    pub async fn compact_session_command_for(
        &self,
        session_id: Option<&str>,
        args: &str,
        requester: Option<&str>,
    ) -> String {
        let Some(session_id) = session_id else {
            return "No active session to compact.".into();
        };
        let instructions = js_trim(args);
        // Under the conversation lock, as Node's: the vendor CLI compacts its
        // own conversation, and a session without one is summarised below.
        let cli = with_session_conversation(session_id, async {
            let Some(s) = self.session(session_id).await? else {
                return Ok(None);
            };
            if !self.root_cli_conversation(&s).await? {
                return Ok(None);
            }
            let requester = requester.unwrap_or(&s.user_id);
            self.models
                .compact_cli(session_id, requester, instructions)
                .await
                .map(Some)
        })
        .await;
        let outcome = match cli {
            Ok(Some(done)) => return done,
            Ok(None) => {
                self.maybe_compact_session(
                    session_id,
                    CompactOptions {
                        force: true,
                        user_instructions: (!instructions.is_empty())
                            .then(|| instructions.to_owned()),
                        requester_id: None,
                    },
                )
                .await
            }
            Err(e) => Err(e),
        };
        match outcome {
            Ok(true) => COMPACTED.into(),
            Ok(false) => NOT_COMPACTED.into(),
            Err(e) => format!("Compaction failed: {e}"),
        }
    }

    /// `maybeCompactSession`: `true` only when a new checkpoint was
    /// committed.
    ///
    /// # Errors
    /// The summary failed (the backoff is recorded first for an automatic
    /// pass), no summary model, a database failure, or a room without a
    /// requester.
    pub async fn maybe_compact_session(
        &self,
        session_id: &str,
        options: CompactOptions,
    ) -> Result<bool, String> {
        with_session_conversation(session_id, async {
            self.pass(session_id, &options).await.map(|p| p.published)
        })
        .await
    }

    async fn session(&self, id: &str) -> Result<Option<SessionData>, String> {
        if uuid::Uuid::parse_str(id).is_err() {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT id::text, user_id::text, kind, coalesce(context, '{}'::jsonb)::text,
                    native_conversation::text
               FROM sessions WHERE id = $1::uuid",
        )
        .bind(id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        let Some(row) = row else { return Ok(None) };
        let json = |t: Option<String>| t.and_then(|t| serde_json::from_str(&t).ok());
        let mut context: Value = json(row.get(3)).unwrap_or_else(|| json!({}));
        // `withNativeConversation`: the column, unless a legacy copy in
        // `context` is later.
        if let Some(column) = json(row.get(4)).filter(|c: &Value| !c.is_null()) {
            let last_at = |s: Option<&Value>| {
                s.and_then(|s| native_messages(s).last())
                    .and_then(|m| m.get("timestamp"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let legacy = context.get("nativeConversation");
            if !(truthy(legacy) && last_at(legacy) > last_at(Some(&column)))
                && let Some(obj) = context.as_object_mut()
            {
                obj.insert("nativeConversation".into(), column);
            }
        }
        Ok(Some(SessionData {
            id: row.get(0),
            user_id: row.get(1),
            kind: row.get(2),
            context,
        }))
    }

    /// `rootCliConversation`: does the latest root agent of the session own
    /// a vendor conversation of the current generation?
    async fn root_cli_conversation(&self, s: &SessionData) -> Result<bool, String> {
        let generation = generation_of(&s.context);
        let cleared_at = s.context.get("clearedAt").and_then(Value::as_str);
        let owners: Vec<String> = s
            .context
            .get("cliSessions")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(key, _)| {
                !CHILD_CLI_SESSION_KEY_PREFIXES
                    .iter()
                    .any(|p| key.starts_with(p))
            })
            .filter(|(_, r)| r.get("generation").and_then(Value::as_str) == Some(&generation))
            .filter(|(_, r)| {
                cleared_at.filter(|c| !c.is_empty()).is_none_or(|c| {
                    r.get("lastUsedAt")
                        .and_then(Value::as_str)
                        .is_some_and(|u| u > c)
                })
            })
            .filter_map(|(_, r)| {
                r.get("ownerAgentId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        if owners.is_empty() {
            return Ok(false);
        }
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT id::text FROM agents
              WHERE session_id = $1::uuid AND user_id = $2 AND parent_agent_id IS NULL
                AND coalesce(metadata->>'companionBriefing', 'false') <> 'true'
                AND (metadata->>'root' = 'true'
                     OR (NOT (coalesce(metadata, '{}'::jsonb) ? 'root') AND role IN ('general', 'orchestrator')))
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&s.id)
        .bind(&s.user_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        Ok(latest.is_some_and(|l| owners.contains(&l)))
    }

    /// `findContextMessages(sessionId, clearedAt, checkpoint?.through, generation)`.
    async fn context_rows(
        &self,
        session_id: &str,
        cleared_at: Option<&str>,
        after: Option<(&str, &str)>,
        generation: &str,
    ) -> Result<Vec<HistoryRow>, String> {
        let rows = sqlx::query(
            "SELECT id::text, role::text, content, coalesce(metadata, '{}'::jsonb)::text,
                    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
               FROM messages
              WHERE session_id = $1::uuid
                AND coalesce(metadata->>'visibility', 'visible') <> 'internal'
                AND role IN ('user', 'assistant')
                AND (metadata->>'sessionGeneration' = $2
                     OR (metadata->>'sessionGeneration' IS NULL
                         AND ($3::text IS NULL OR created_at > $3::timestamptz)))
                AND ($4::text IS NULL OR (created_at, id) > ($4::timestamptz, $5::uuid))
              ORDER BY created_at DESC, id DESC LIMIT $6",
        )
        .bind(session_id)
        .bind(generation)
        .bind(cleared_at.filter(|c| !c.is_empty()))
        .bind(after.map(|a| a.1))
        .bind(after.map(|a| a.0))
        .bind(CONTEXT_MESSAGE_CAP)
        .fetch_all(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        let mut out: Vec<HistoryRow> = rows
            .iter()
            .map(|r| HistoryRow {
                id: r.get(0),
                role: r.get(1),
                content: r.get(2),
                metadata: serde_json::from_str(&r.get::<String, _>(3)).unwrap_or(Value::Null),
                created_at: r.get(4),
            })
            .collect();
        out.reverse();
        Ok(out)
    }

    /// `sessionContextWindow`: the window of the model the native snapshot
    /// last ran on, else of the default model, else the configured one.
    async fn context_window(&self, s: &SessionData) -> i32 {
        let fallback = self.config.context_window_size;
        let registry = ModelRegistry::new(self.db.clone());
        let native = s.context.get("nativeConversation");
        let name = native
            .and_then(|n| n.get("modelName"))
            .and_then(Value::as_str);
        let model = native.and_then(|n| n.get("model")).and_then(Value::as_str);
        let row = async {
            if let Some(n) = name.filter(|n| !n.is_empty())
                && let Some(r) = registry.get_model(n).await?
            {
                return Ok(Some(r));
            }
            if let Some(m) = model.filter(|m| !m.is_empty())
                && let Some(r) = registry.get_model_by_model_id(m, Some(&s.user_id)).await?
            {
                return Ok(Some(r));
            }
            registry.get_default_model().await
        };
        match row.await {
            Ok(row) => usable_context_window(row.map(|r| r.context_window), fallback),
            Err(err) => {
                let err: sqlx::Error = err;
                tracing::warn!(%err, session_id = s.id, "Session model window unavailable; compaction uses the configured window");
                fallback
            }
        }
    }

    /// `belowCompactionThreshold`: settled from one aggregate, without
    /// reading the rows.
    async fn below_threshold(&self, s: &SessionData, trigger: usize) -> Result<bool, String> {
        let generation = generation_of(&s.context);
        let checkpoint = checkpoint_of(&s.context, &generation);
        let through = checkpoint.and_then(through_of);
        let (rows, bytes): (i64, i64) = sqlx::query_as(
            "SELECT count(*)::int8,
                    coalesce(sum(octet_length(content) + coalesce(octet_length(metadata->>'promptContext'), 0)), 0)::int8
               FROM messages
              WHERE session_id = $1::uuid
                AND coalesce(metadata->>'visibility', 'visible') <> 'internal'
                AND role IN ('user', 'assistant')
                AND (metadata->>'sessionGeneration' = $2
                     OR (metadata->>'sessionGeneration' IS NULL
                         AND ($3::text IS NULL OR created_at > $3::timestamptz)))
                AND ($4::text IS NULL OR (created_at, id) > ($4::timestamptz, $5::uuid))",
        )
        .bind(&s.id)
        .bind(&generation)
        .bind(s.context.get("clearedAt").and_then(Value::as_str).filter(|c| !c.is_empty()))
        .bind(through.map(|t| t.1))
        .bind(through.map(|t| t.0))
        .fetch_one(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        if usize::try_from(rows).unwrap_or(usize::MAX) >= COMPACTION_MESSAGE_THRESHOLD {
            return Ok(false);
        }
        let mut total = usize::try_from(bytes).unwrap_or(usize::MAX);
        if let Some(summary) = checkpoint
            .and_then(|c| c.get("summary"))
            .and_then(Value::as_str)
        {
            total += summary.len() + 64;
        }
        for m in s
            .context
            .get("nativeConversation")
            .map(native_messages)
            .unwrap_or_default()
        {
            total += m.get("content").and_then(Value::as_str).map_or(0, str::len);
            if let Some(calls) = m.get("toolCalls").filter(|c| truthy(Some(c))) {
                total += octipus_models::js::stringify(calls).len();
            }
        }
        #[allow(clippy::cast_precision_loss)]
        Ok((total as f64) / 2.0 < trigger as f64)
    }

    /// `patchContextIfGeneration`, with `nativeConversation` going to its
    /// own column and, with `keep_child_cli`, `cliSessions` keeping only the
    /// child task sessions.
    async fn patch_context(
        &self,
        session_id: &str,
        generation: &str,
        mut patch: Map<String, Value>,
        keep_child_cli: bool,
    ) -> Result<bool, String> {
        let snapshot = patch.remove("nativeConversation");
        let mut context = if snapshot.is_some() {
            "(coalesce(context, '{}'::jsonb) - 'nativeConversation') || $3::jsonb".to_owned()
        } else {
            "coalesce(context, '{}'::jsonb) || $3::jsonb".to_owned()
        };
        if keep_child_cli {
            context = format!(
                "{context} || jsonb_build_object('cliSessions', coalesce((
                   SELECT jsonb_object_agg(e.key, e.value)
                     FROM jsonb_each(CASE WHEN jsonb_typeof(context -> 'cliSessions') = 'object'
                                          THEN context -> 'cliSessions' ELSE '{{}}'::jsonb END) AS e
                    WHERE EXISTS (SELECT 1 FROM unnest($5::text[]) AS p(prefix) WHERE starts_with(e.key, p.prefix))
                 ), '{{}}'::jsonb))"
            );
        }
        let column = if snapshot.is_some() {
            ", native_conversation = $4::jsonb"
        } else {
            ""
        };
        let sql = format!(
            "UPDATE sessions SET context = {context}{column}, updated_at = now()
              WHERE id = $1::uuid
                AND coalesce(context->>'conversationGeneration', context->>'clearedAt', '') = $2
              RETURNING id"
        );
        let snapshot = snapshot.filter(|s| !s.is_null()).map(|s| s.to_string());
        let prefixes: Vec<String> = CHILD_CLI_SESSION_KEY_PREFIXES
            .iter()
            .map(|p| (*p).to_owned())
            .collect();
        let updated = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(session_id)
            .bind(generation)
            .bind(Value::Object(patch).to_string())
            .bind(snapshot)
            .bind(prefixes)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| e.to_string())?;
        Ok(updated.is_some())
    }

    /// `recordFailedPass`: the next automatic pass waits out its backoff. A
    /// failed write is logged; the caller's own outcome stands.
    async fn record_failed_pass(&self, session_id: &str, generation: &str, state: Option<&Value>) {
        let mut next = state
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let passes = state
            .and_then(|s| s.get("failedPasses"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            + 1.0;
        next.insert("lastFailedAt".into(), json!(now_iso()));
        next.insert("failedPasses".into(), js_num(passes));
        let mut patch = Map::new();
        patch.insert("compactionState".into(), Value::Object(next));
        match self
            .patch_context(session_id, generation, patch, false)
            .await
        {
            Ok(_) => tracing::warn!(
                session_id,
                failed_passes = passes,
                "Session compaction failed; automatic passes back off"
            ),
            Err(err) => {
                tracing::warn!(%err, session_id, "Could not record a failed compaction pass");
            }
        }
    }

    #[allow(clippy::too_many_lines)] // one port of maybeCompactSession
    async fn pass(&self, session_id: &str, options: &CompactOptions) -> Result<Pass, String> {
        let not = Ok(Pass { published: false });
        let session = self.session(session_id).await?;
        let manual = options.force || options.user_instructions.is_some();
        if let Some(s) = &session {
            if s.kind == "room" {
                // ponytail: a room pass with its requester (`compactRoom`)
                // arrives with the room turn port.
                return Err(if options.requester_id.is_none() {
                    ROOM_NEEDS_REQUESTER.into()
                } else {
                    "Room compaction is not available on this server yet".into()
                });
            }
            if truthy(s.context.get("companionSupervisor")) && !manual {
                return not;
            }
            // A space on another install (`contentStorageOff`).
            if truthy(s.context.get("remoteRoom")) {
                return not;
            }
            if self.root_cli_conversation(s).await? {
                return not;
            }
        }
        let state = session
            .as_ref()
            .and_then(|s| s.context.get("compactionState"))
            .cloned();
        if !manual
            && let Some(retry_at) = compaction_retry_at(state.as_ref())
            && now_ms() < retry_at
        {
            return not;
        }
        let trigger = match &session {
            Some(s) => compaction_trigger_tokens(
                usize::try_from(self.context_window(s).await).unwrap_or_default(),
            ),
            None => COMPACTION_TRIGGER_MIN_TOKENS,
        };
        if !manual
            && let Some(s) = &session
            && self.below_threshold(s, trigger).await?
        {
            return not;
        }
        // `readSessionHistory` (re-read: the session may have moved on).
        let Some(s) = self.session(session_id).await? else {
            return not;
        };
        let generation = generation_of(&s.context);
        let checkpoint = checkpoint_of(&s.context, &generation).cloned();
        let rows = self
            .context_rows(
                session_id,
                s.context.get("clearedAt").and_then(Value::as_str),
                checkpoint.as_ref().and_then(through_of),
                &generation,
            )
            .await?;
        if rows.len() < 2 {
            return not;
        }
        let entry_id = checkpoint.as_ref().and_then(|c| c.get("entryId"));
        // The native snapshot continues this checkpoint of this generation.
        let native = s
            .context
            .get("nativeConversation")
            .filter(|n| truthy(Some(n)))
            .filter(|n| {
                n.get("generation").and_then(Value::as_str) == Some(generation.as_str())
                    && n.get("checkpointId") == entry_id
            });
        let ack_id = native
            .and_then(|n| n.pointer("/acknowledged/id"))
            .and_then(Value::as_str);
        let active: Vec<Message> = match native {
            Some(n) => {
                let ack = ack_id.and_then(|a| rows.iter().position(|r| r.id == a));
                native_messages(n)
                    .iter()
                    .map(native_message)
                    .chain(
                        rows[ack.map_or(0, |i| i + 1)..]
                            .iter()
                            .map(to_context_message),
                    )
                    .collect()
            }
            None => checkpoint
                .as_ref()
                .and_then(|c| c.get("summary"))
                .and_then(Value::as_str)
                .map(|summary| Message::user(format!("{CHECKPOINT_PREFIX}\n{summary}")))
                .into_iter()
                .chain(rows.iter().map(to_context_message))
                .collect(),
        };
        let tokens_before = calculate_total_tokens(&active);
        if !manual && rows.len() < COMPACTION_MESSAGE_THRESHOLD && tokens_before < trigger {
            return not;
        }
        let state = s.context.get("compactionState");
        let decision = decide_compaction(tokens_before, state, &self.config, now_ms());
        let allowed = match decision {
            CompactionDecision::Allow(reason) => Some(reason),
            _ => None,
        };
        if !manual && allowed.is_none() {
            return not;
        }
        // Summarise a contiguous prefix; keep whole user/answer pairs.
        let mut boundary = rows.len().saturating_sub(6).max(1);
        while boundary < rows.len() && rows[boundary].role != "user" {
            boundary += 1;
        }
        if boundary == rows.len() {
            return not;
        }
        let keep = rows.len() - boundary;
        let prefix = &rows[..boundary];
        let model = self.models.summary_model(session_id).await?;
        let mut summary_input: Vec<Message> = prefix.iter().map(to_context_message).collect();
        let mut native_tail: Option<Vec<Value>> = None;
        if let Some(n) = native {
            let messages = native_messages(n);
            let without_checkpoints = |ms: &[Value]| -> Vec<Message> {
                ms.iter()
                    .filter(|m| !is_checkpoint_message(m))
                    .map(native_message)
                    .collect()
            };
            let at = messages.iter().position(|m| {
                m.get("sourceMessageId").and_then(Value::as_str) == Some(rows[boundary].id.as_str())
            });
            if let Some(nb) = at.filter(|nb| *nb > 0) {
                native_tail = Some(messages[nb..].to_vec());
                summary_input = without_checkpoints(&messages[..nb]);
            } else if let Some(ai) = ack_id.and_then(|a| prefix.iter().position(|r| r.id == a)) {
                summary_input = without_checkpoints(messages);
                summary_input.extend(prefix[ai + 1..].iter().map(to_context_message));
            }
        }
        let previous_file_ops = checkpoint
            .as_ref()
            .and_then(|c| c.get("fileOps"))
            .map(FileOperations::from_json);
        let billed = Billed {
            model: &model,
            db: &self.db,
            user_id: &s.user_id,
        };
        let result = create_checkpoint_summary(
            &summary_input,
            &billed,
            &model.row.model_id,
            CheckpointOptions {
                previous_summary: checkpoint
                    .as_ref()
                    .and_then(|c| c.get("summary"))
                    .and_then(Value::as_str),
                previous_file_ops: previous_file_ops.as_ref(),
                user_instructions: options.user_instructions.as_deref(),
            },
        )
        .await;
        let result = match result {
            Ok(r) if !r.summary_text.trim().is_empty() => r,
            Ok(_) => {
                if !manual {
                    self.record_failed_pass(session_id, &generation, state)
                        .await;
                }
                return not;
            }
            Err(e) => {
                if !manual {
                    self.record_failed_pass(session_id, &generation, state)
                        .await;
                }
                return Err(e);
            }
        };
        let summary = result.content.clone();
        let mut after = vec![Message::user(summary.clone())];
        match &native_tail {
            Some(tail) => after.extend(tail.iter().map(native_message)),
            None => after.extend(rows[rows.len() - keep..].iter().map(to_context_message)),
        }
        let tokens_after = calculate_total_tokens(&after);
        #[allow(clippy::cast_precision_loss)]
        let savings = if tokens_before > 0 {
            (tokens_before as f64 - tokens_after as f64) / tokens_before as f64
        } else {
            0.0
        };
        if savings < self.config.min_savings_ratio && !manual {
            let passes = state
                .and_then(|s| s.get("ineffectivePasses"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                + 1.0;
            let mut patch = Map::new();
            patch.insert(
                "compactionState".into(),
                json!({ "lastCompactedAt": now_iso(), "lastCompactTokens": tokens_before,
                        "lastSavingsRatio": savings, "compactionIneffective": true,
                        "ineffectivePasses": js_num(passes) }),
            );
            let stalled = self
                .patch_context(session_id, &generation, patch, false)
                .await?;
            if stalled && let Some(hub) = &self.hub {
                #[allow(clippy::cast_precision_loss)]
                let next = (tokens_before as f64 * self.config.growth_multiplier).ceil();
                hub.publish_event(NewEvent::new(
                    "session.compaction_stalled",
                    "session-compaction",
                    Some(&s.user_id),
                    Some(session_id),
                    json!({ "sessionId": session_id, "ratio": savings,
                            "ineffectivePasses": js_num(passes), "nextEligibleTokens": js_num(next) }),
                ));
            }
            return not;
        }
        let last = &prefix[prefix.len() - 1];
        let parent = entry_id.and_then(Value::as_str);
        let entry: String = sqlx::query_scalar(
            "INSERT INTO compaction_entries
               (session_id, parent_entry_id, summary, file_ops, user_instructions,
                tokens_before, tokens_after, savings_ratio, messages_summarized, trigger_reason)
             VALUES ($1::uuid, $2::uuid, $3, $4::jsonb, $5, $6, $7, $8, $9, $10)
             RETURNING id::text",
        )
        .bind(session_id)
        .bind(parent)
        .bind(&result.summary_text)
        .bind(result.file_ops.to_json().to_string())
        .bind(options.user_instructions.as_deref())
        .bind(i32::try_from(tokens_before).unwrap_or(i32::MAX))
        .bind(i32::try_from(tokens_after).unwrap_or(i32::MAX))
        .bind(
            #[allow(clippy::cast_possible_truncation)]
            {
                savings as f32
            },
        )
        .bind(i32::try_from(prefix.len()).unwrap_or(i32::MAX))
        .bind(if manual {
            "force"
        } else {
            allowed.unwrap_or("force")
        })
        .fetch_one(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        let rotated = match (native, native_tail) {
            (Some(n), Some(mut tail)) => {
                strip_signed_json(&mut tail);
                let mut messages = vec![json!({ "role": "user",
                    "content": format!("{CHECKPOINT_PREFIX}\n{summary}"), "timestamp": last.created_at })];
                messages.extend(tail);
                let mut rotated = n.clone();
                if let Some(obj) = rotated.as_object_mut() {
                    obj.insert("checkpointId".into(), json!(entry));
                    obj.insert(
                        "messages".into(),
                        Value::Array(cap_native_snapshot(messages)),
                    );
                }
                rotated
            }
            _ => Value::Null,
        };
        let mut patch = Map::new();
        patch.insert(
            "checkpoint".into(),
            json!({ "generation": generation,
                    "through": { "id": last.id, "createdAt": last.created_at },
                    "summary": summary, "fileOps": result.file_ops.to_json(), "entryId": entry }),
        );
        patch.insert(
            "compactionState".into(),
            json!({ "lastCompactedAt": now_iso(), "lastCompactTokens": tokens_before,
                    "lastSavingsRatio": savings, "ineffectivePasses": 0, "compactionIneffective": false }),
        );
        patch.insert("nativeConversation".into(), rotated);
        let published = self
            .patch_context(session_id, &generation, patch, true)
            .await?;
        // ponytail: on-compaction memory extraction (`extractionCadence:
        // on_compaction`, not the default) arrives with the turn memory port.
        if published {
            tracing::info!(
                session_id,
                tokens_before,
                tokens_after,
                savings,
                "Session checkpoint committed; vendor conversations rotated"
            );
        }
        Ok(Pass { published })
    }
}

/// The checkpoint of this generation.
pub(crate) fn checkpoint_of<'a>(context: &'a Value, generation: &str) -> Option<&'a Value> {
    context
        .get("checkpoint")
        .filter(|c| c.get("generation").and_then(Value::as_str) == Some(generation))
}

/// `checkpoint.through` as `(id, createdAt)`.
pub(crate) fn through_of(checkpoint: &Value) -> Option<(&str, &str)> {
    let t = checkpoint.get("through")?;
    Some((
        t.get("id").and_then(Value::as_str)?,
        t.get("createdAt").and_then(Value::as_str)?,
    ))
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::cast_precision_loss)]
mod tests {
    use super::*;

    const CFG: CompactionConfig = CompactionConfig {
        min_savings_ratio: 0.1,
        growth_multiplier: 2.0,
        hard_ceiling: 1_000_000.0,
        context_window_size: 32_000,
    };

    #[test]
    fn trigger_tokens_follow_the_window_within_bounds() {
        assert_eq!(compaction_trigger_tokens(32_000), 16_000);
        assert_eq!(
            compaction_trigger_tokens(200_000),
            COMPACTION_TRIGGER_MAX_TOKENS
        );
        assert_eq!(
            compaction_trigger_tokens(1_000_000),
            COMPACTION_TRIGGER_MAX_TOKENS
        );
        assert_eq!(
            compaction_trigger_tokens(4_000),
            COMPACTION_TRIGGER_MIN_TOKENS
        );
        assert_eq!(usable_context_window(Some(0), 32_000), 32_000);
        assert_eq!(usable_context_window(Some(999), 32_000), 32_000);
        assert_eq!(usable_context_window(Some(1_000), 32_000), 1_000);
        assert_eq!(usable_context_window(None, 8_000), 8_000);
    }

    #[test]
    fn trigger_clamps_and_integer_division_match_node_at_boundaries() {
        for (window, expected) in [
            (0, 8_000),
            (15_999, 8_000),
            (16_000, 8_000),
            (16_001, 8_000),
            (16_002, 8_001),
            (127_999, 63_999),
            (128_000, 64_000),
            (128_001, 64_000),
            (usize::MAX, 64_000),
        ] {
            assert_eq!(compaction_trigger_tokens(window), expected, "{window}");
        }
        assert_eq!(usable_context_window(Some(-1), 32_000), 32_000);
    }

    #[test]
    fn invalid_failure_dates_do_not_block_and_backoff_expiry_is_inclusive() {
        for state in [
            json!({"lastFailedAt":"invalid", "failedPasses":1}),
            json!({"lastFailedAt":null, "failedPasses":1}),
            json!({"lastFailedAt":"2026-01-01T00:00:00.000Z", "failedPasses":0}),
        ] {
            assert_eq!(compaction_retry_at(Some(&state)), None);
        }
        let state = json!({"lastFailedAt":"2026-01-01T00:00:00.000Z", "failedPasses":1});
        let retry = compaction_retry_at(Some(&state)).unwrap();
        assert_eq!(
            decide_compaction(0, Some(&state), &CFG, retry - 1.0),
            CompactionDecision::FailedBackingOff { retry_at: retry }
        );
        assert_eq!(
            decide_compaction(0, Some(&state), &CFG, retry),
            CompactionDecision::Allow("first-pass")
        );
    }

    #[test]
    fn benchmark_automatic_backoff_decisions_without_a_timing_gate() {
        let state = json!({"lastFailedAt":"2026-01-01T00:00:00.000Z", "failedPasses":1});
        let retry = compaction_retry_at(Some(&state)).unwrap();
        let started = std::time::Instant::now();
        for _ in 0..10_000 {
            assert_eq!(
                decide_compaction(
                    std::hint::black_box(1_000_000),
                    Some(&state),
                    &CFG,
                    retry - 1.0
                ),
                CompactionDecision::FailedBackingOff { retry_at: retry }
            );
        }
        eprintln!(
            "10000 automatic compaction backoff decisions: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn failed_passes_back_off_exponentially_up_to_the_cap() {
        let at = parse_ms("2026-12-01T10:00:00.000Z").unwrap() as f64;
        let retry = |passes: u32| {
            compaction_retry_at(Some(
                &json!({ "lastFailedAt": "2026-12-01T10:00:00.000Z", "failedPasses": passes }),
            ))
            .unwrap()
                - at
        };
        assert_eq!(retry(1), COMPACTION_FAILURE_BACKOFF_MS);
        assert_eq!(retry(3), 4.0 * COMPACTION_FAILURE_BACKOFF_MS);
        assert_eq!(retry(30), COMPACTION_FAILURE_BACKOFF_MAX_MS);
        assert_eq!(compaction_retry_at(None), None);
        assert_eq!(
            compaction_retry_at(Some(&json!({ "failedPasses": 2 }))),
            None
        );
        assert_eq!(
            compaction_retry_at(Some(
                &json!({ "lastFailedAt": "2026-12-01T10:00:00.000Z", "failedPasses": 0 })
            )),
            None
        );
        let state = json!({ "lastFailedAt": "2026-12-01T10:00:00.000Z", "failedPasses": 1,
                            "lastCompactedAt": "x", "lastCompactTokens": 10 });
        assert_eq!(
            decide_compaction(10_000_000, Some(&state), &CFG, at + 1.0),
            CompactionDecision::FailedBackingOff {
                retry_at: at + COMPACTION_FAILURE_BACKOFF_MS
            }
        );
        assert!(matches!(
            decide_compaction(
                10_000,
                Some(&state),
                &CFG,
                at + COMPACTION_FAILURE_BACKOFF_MS
            ),
            CompactionDecision::Allow(_)
        ));
    }

    #[test]
    fn decision_matrix_matches_decide_compaction() {
        let now = 0.0;
        assert_eq!(
            decide_compaction(1, None, &CFG, now),
            CompactionDecision::Allow("first-pass")
        );
        assert_eq!(
            decide_compaction(1, Some(&json!({ "lastCompactedAt": "x" })), &CFG, now),
            CompactionDecision::Allow("first-pass")
        );
        let done = json!({ "lastCompactedAt": "x", "lastCompactTokens": 1000, "compactionIneffective": false });
        assert_eq!(
            decide_compaction(1, Some(&done), &CFG, now),
            CompactionDecision::Allow("no-prior-stall")
        );
        let stalled = json!({ "lastCompactedAt": "x", "lastCompactTokens": 1001, "compactionIneffective": true });
        assert_eq!(
            decide_compaction(1_000_000, Some(&stalled), &CFG, now),
            CompactionDecision::Allow("hard-ceiling")
        );
        assert_eq!(
            decide_compaction(2002, Some(&stalled), &CFG, now),
            CompactionDecision::Allow("growth-threshold")
        );
        assert_eq!(
            decide_compaction(2001, Some(&stalled), &CFG, now),
            CompactionDecision::StalledAwaitingGrowth {
                next_eligible_tokens: 2002.0
            }
        );
    }

    #[test]
    fn a_stored_message_keeps_the_images_its_author_attached() {
        let row = HistoryRow {
            id: "1".into(),
            role: "user".into(),
            content: "look".into(),
            metadata: json!({ "attachments": [
                { "type": "image", "source": "user", "path": "a.png", "mimeType": "image/png" },
                { "type": "image", "source": "assistant", "path": "b.png", "mimeType": "image/png" },
                { "type": "file", "source": "user", "path": "c.pdf", "mimeType": "application/pdf" },
            ]}),
            created_at: String::new(),
        };
        let message = to_context_message(&row);
        let paths: Vec<_> = message.media.iter().map(|m| m.path.as_deref()).collect();
        assert_eq!(paths, [Some("a.png")]);
        assert_eq!(native_message(&context_json(&row)).media, message.media);
    }

    #[test]
    fn context_messages_omit_channel_transcripts_and_space_context() {
        let row = |meta: Value| HistoryRow {
            id: "1".into(),
            role: "user".into(),
            content: "hi".into(),
            metadata: meta,
            created_at: String::new(),
        };
        assert_eq!(to_context_message(&row(json!({}))).content, "hi");
        let ctx = "a --- GROUP CHANNEL CONTEXT ab12:\nx\n--- END GROUP CHANNEL CONTEXT ab12 --- b\n\n--- SPACE TURN CONTEXT 0123456789ab (this turn only) ---\ny\n--- END SPACE TURN CONTEXT 0123456789ab --- [Tasks you took on in this thread. z leave the task open.]";
        assert_eq!(
            to_context_message(&row(json!({ "promptContext": ctx }))).content,
            "a [channel transcript of that turn omitted] b [taken tasks of that turn omitted]\n\nhi"
        );
        for re in [&*GROUP_TRANSCRIPT, &*TAKEN_TASKS, &*SPACE_TURN] {
            assert!(re.compiled());
        }
    }

    #[test]
    fn native_snapshot_is_capped_from_the_head_without_orphan_tool_results() {
        let (big, mid) = ("x".repeat(600_000), "x".repeat(200_000));
        let messages = vec![
            json!({ "role": "user", "content": big }),
            json!({ "role": "tool", "content": "r" }),
            json!({ "role": "user", "content": mid, "providerRaw": { "anthropicContent": [{ "type": "thinking" }] } }),
            json!({ "role": "assistant", "content": mid }),
        ];
        let kept = cap_native_snapshot(messages);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["role"], "user");
        assert!(kept[0].get("providerRaw").is_none());
        let small = vec![json!({ "role": "user", "content": "a" })];
        assert_eq!(cap_native_snapshot(small.clone()), small);
    }
}
