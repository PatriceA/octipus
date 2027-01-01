//! The agent loop (`AgentWorker.loop` in `src/core/agent-worker.ts`): call
//! the model, run the tools it asks for, feed the results back, until it
//! answers in text or its iteration budget is spent.
//!
//! Ported here: input/output guards, steering at every model call, tool-output
//! truncation, proactive and regular compaction, the context-overflow
//! compact-and-retry, transient-error retries with backoff, the pre-flight
//! token budget, the tool failure streak, and the graceful no-tools summary
//! at the iteration limit. Not yet: wall-clock races, quotas and spend
//! budgets, persistence and plan/inline-UI/toolshim recoveries; they arrive
//! with the items that own them. With an [`AgentHandle`]
//! attached ([`Agent::with_handle`]) the loop reports iterations, streamed
//! text and tool calls through it and stops when the handle is stopped.

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use octipus_models::{
    ClassifiedError, Completion, FailoverReason, Media, Message, Request, Role, ToolSpec,
    billable_tokens, estimate_tokens,
};
use serde_json::{Value, json};

use crate::agent_manager::{AgentEventKind, AgentHandle, ForkSeed};
use crate::compaction::{
    AUTO_COMPACT_FILL, AUTO_COMPACT_TOKENS, CompactionOptions, calculate_total_tokens,
    compact_messages_with_summary, should_compact_tool_outputs, strip_signed_reasoning,
    truncate_oldest_tool_outputs, truncate_tool_outputs_for_overflow,
};
use crate::guards::{
    FailureStreak, GuardAction, RepeatedFailures, StreakVerdict, block_response,
    ensure_child_relay, guard_input, guard_output, skill_key, strip_swarm_scaffolding,
};
use crate::model::ChatModel;
use crate::prompt::{assemble_system_prompt, build_pre_hook_volatile_parts};
use crate::steering::Steering;
use crate::swarm::{ChildResult, ChildStatus, DetachedChildren};
use crate::tool_errors::{ErrorClass, invalid_call, safe_read, skill_tool};
use crate::tool_events;
use crate::trajectories::{RunLog, ToolStep};

type ToolFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;

/// Runs a tool by name: `None` when it serves no such tool. As the loop's
/// fallback ([`Agent::with_tool_fallback`]) it runs a registered tool the
/// model was not shown (Node's lazy discovery: `describe_tool`, then a call
/// by name).
pub type ToolExecutor = Arc<dyn Fn(&str, Value) -> Option<ToolFuture> + Send + Sync>;

/// A tool the model may call: its schema and its handler. The handler's
/// `Err` text goes back to the model as the tool result.
pub struct Tool {
    pub spec: ToolSpec,
    run: Box<dyn Fn(Value) -> ToolFuture + Send + Sync>,
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.spec.name)
            .finish_non_exhaustive()
    }
}

impl Tool {
    pub fn new<F, Fut>(spec: ToolSpec, run: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, String>> + Send + 'static,
    {
        Self {
            spec,
            run: Box::new(move |args| Box::pin(run(args))),
        }
    }
}

/// Node's `AgentWorkerConfig`, the fields the loop reads.
#[derive(Debug, Clone)]
pub struct LoopConfig {
    /// Model id sent with every request (and used for summaries).
    pub model: String,
    pub max_iterations: usize,
    /// Tokens; every compaction threshold is a fraction of it.
    pub context_window: usize,
    /// Billable tokens the run may spend; 0 = unlimited.
    pub max_token_budget: u64,
    pub tool_output_soft_cap: usize,
    /// First transient-error backoff; doubles per retry (Node: 2 s, 4 s, 8 s).
    pub retry_backoff: Duration,
}

/// Why a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    /// The model answered in text.
    Answered,
    /// The input guard refused the message; no model call was made.
    Blocked,
    /// The iteration budget ran out; the text is the graceful summary.
    IterationLimit,
    /// The model answered after a streak of failed tool rounds without a
    /// success since: the text explains why, the task is not done.
    GaveUp,
}

/// The result of one turn.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOutcome {
    pub text: String,
    pub end: RunEnd,
    pub iterations: usize,
    /// Input-guard categories the message matched.
    pub guard_flags: Vec<&'static str>,
    /// The output-guard flag when the reply was replaced.
    pub output_replaced: Option<&'static str>,
    pub billable_tokens: u64,
    /// The model answered with no text; `text` is the stand-in. The root
    /// turn then falls back to its last status message.
    pub empty: bool,
    /// The answering call's billable tokens (`accountedBillableTokens` of
    /// the final completion, what the root adds to the session's count).
    // ponytail: 0 on the iteration-limit summary; Node counts that call too.
    pub answer_tokens: u64,
}

/// Why a run failed.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Model(#[from] ClassifiedError),
    #[error("token budget exceeded before the call: {projected} projected of {cap} (used {used})")]
    BudgetExceeded { used: u64, projected: u64, cap: u64 },
    /// The agent's handle was stopped mid-run.
    #[error("Agent stopped")]
    Stopped,
}

const MAX_TRANSIENT_RETRIES: u32 = 3;
/// How full the window may get before old thinking is forgotten: below the
/// 80% at which the history is summarised.
const THINKING_FILL: f64 = 0.7;
const NO_RESPONSE: &str = "I was unable to generate a response.";

fn is_context_overflow(e: &ClassifiedError) -> bool {
    e.reason == FailoverReason::ContextTooBig
        || [
            "ContextWindowExceeded",
            "context_length_exceeded",
            "maximum context length",
        ]
        .iter()
        .any(|s| e.message.contains(s))
}

/// Node's `isTransientDnsError`.
fn is_transient_dns(message: &str) -> bool {
    message.contains("Temporary failure in name resolution") || message.contains("EAI_AGAIN")
}

/// Node's `isFatalConnectionFailure`: a dead endpoint, surfaced at once.
fn is_fatal_connection(e: &ClassifiedError) -> bool {
    e.reason == FailoverReason::EndpointUnreachable
        || (!is_transient_dns(&e.message)
            && [
                "APIConnectionError",
                "Cannot connect to host",
                "ECONNREFUSED",
                "Name or service not known",
                "ENOTFOUND",
                "getaddrinfo",
            ]
            .iter()
            .any(|s| e.message.contains(s)))
}

/// The agent loop's transient test: the classification, or the message
/// text Node also matches (parse failures, 5xx, rate limits).
fn is_transient(e: &ClassifiedError) -> bool {
    let m = &e.message;
    e.is_retryable()
        || is_transient_dns(m)
        || [
            "JSON",
            "parse",
            "Unterminated",
            "500",
            "502",
            "503",
            "rate_limit",
            "overloaded",
            "Value looks like object",
            "find closing '}' symbol",
        ]
        .iter()
        .any(|s| m.contains(s))
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn fraction(n: usize, f: f64) -> usize {
    (n as f64 * f).floor() as usize
}

/// One completed model call of the loop, for usage accounting.
#[derive(Debug, Clone)]
pub struct ModelCall {
    /// The loop iteration the call served (Node's `accountingMetadata.iteration`).
    pub iteration: usize,
    pub usage: octipus_models::Usage,
    /// The model the provider says answered.
    pub model: String,
    pub request_id: Option<String>,
}

/// Awaited after every completed loop call (Node's `recordProviderUsage`,
/// which the instrumented provider awaits before returning the answer).
pub type UsageSink =
    Arc<dyn Fn(ModelCall) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

/// Awaited for every tool result (Node's `messageRepository.create` of the
/// `tool` row in `buildToolMessages`): tool call id, tool name, and the result
/// or the error text the model reads instead.
/// `Some(reason)` when the row could not be saved: the agent sees it as a
/// tool error and the turn goes on (known issue #18).
pub type ToolSink = Arc<
    dyn Fn(
            String,
            String,
            Result<String, String>,
        ) -> futures_util::future::BoxFuture<'static, Option<String>>
        + Send
        + Sync,
>;

/// Awaited with the agent's id and what the model wrote in a reply that did
/// not become the answer: beside tool calls, or overtaken by a new message.
pub type ProseSink =
    Arc<dyn Fn(String, String) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

/// Summary calls go to the run's log like the loop's own.
struct Logged<'a, M> {
    model: &'a M,
    log: Option<&'a RunLog>,
}

impl<M: ChatModel> ChatModel for Logged<'_, M> {
    async fn complete(&self, req: &Request) -> Result<Completion, ClassifiedError> {
        let started = std::time::Instant::now();
        let out = self.model.complete(req).await;
        if let Some(log) = self.log {
            log.side_call(&req.model, &out, started.elapsed());
        }
        out
    }
}

/// One agent: its history, tools and steering queue. A root turn is
/// [`Agent::run`] on an agent whose system prompt is the `general` role's.
pub struct Agent<M> {
    model: M,
    config: LoopConfig,
    /// The cacheable system prompt; each turn appends its volatile tier.
    system_prompt: String,
    tools: Vec<Tool>,
    messages: Vec<Message>,
    steering: Steering,
    tools_disabled: bool,
    billable: u64,
    failures: FailureStreak,
    repeats: RepeatedFailures,
    /// Hashes of the last request's parts, to log where the next one changes.
    last_shape: std::sync::Mutex<Vec<u64>>,
    handle: Option<Arc<AgentHandle>>,
    usage_sink: Option<UsageSink>,
    tool_sink: Option<ToolSink>,
    prose_sink: Option<ProseSink>,
    /// A composed turn tier (`ComposedRoot`): it opens the user message and
    /// the system prompt stays static, as Node's worker splits them.
    prompt_context: Option<String>,
    /// The images attached to the next user message.
    turn_media: Vec<Media>,
    /// The static prompt as two system messages, the install tier first
    /// (`splitSharedPrefix`, Node's `cacheBreak` message).
    system_split: Option<(String, String)>,
    /// How many system messages `set_system` placed at the front.
    system_slots: usize,
    /// Registered tools not advertised to the model.
    fallback: Option<ToolExecutor>,
    /// Tools whose call ends the run's tool use (`final`).
    final_tools: Vec<String>,
    /// Where this turn's messages after its user message start in `messages`.
    turn_from: usize,
    /// This turn's messages a compaction took out of `messages`.
    turn_compacted: Vec<Message>,
    log: Option<RunLog>,
    /// [`Agent::with_recovery`]'s route.
    recovery: Option<String>,
}

/// How far a turn is, across its answers.
struct Progress {
    max_iterations: usize,
    iteration: usize,
    /// What children reported that were collected before the answer; it must
    /// be in there.
    reported: Vec<String>,
    /// An answer was written without them: the turn that merges them failed.
    unmerged: bool,
}

/// The pause before a failed read runs again.
const READ_RETRY_DELAY: Duration = Duration::from_millis(250);

fn step<'a>(
    name: &'a str,
    id: Option<&'a str>,
    batch: (usize, usize),
    took: Option<Duration>,
) -> ToolStep<'a> {
    ToolStep {
        name,
        id,
        batch: Some(batch),
        error: None,
        took,
    }
}

fn same_problem(first: usize) -> String {
    format!(
        "Not run: the same problem as call {} of this batch. Its answer says what to do instead.",
        first + 1
    )
}

/// What the calls of one batch were already told, so equivalent invalid
/// calls get one correction.
#[derive(Debug, Default)]
struct Corrections {
    /// Problem → the call that was told.
    told: std::collections::HashMap<String, usize>,
    routed: bool,
}

impl Corrections {
    fn seen(&self, call: &octipus_models::ToolCall) -> Option<usize> {
        self.told
            .get(&skill_key(&call.name, &call.arguments)?)
            .copied()
    }

    /// The answer to a call that cannot run because of `why`.
    fn invalid(
        &mut self,
        call: &octipus_models::ToolCall,
        why: &str,
        route: &str,
        at: usize,
    ) -> String {
        if let Some(first) = self.told.get(why) {
            return same_problem(*first);
        }
        self.told.insert(why.to_owned(), at);
        let mut text = format!("Not run: {why} Change the call; the same one is refused again.");
        self.add_route(&call.name, &mut text, route);
        text
    }

    /// Add the way out to the failed skill reference `error` of a call that
    /// ran, and remember it for the rest of the batch.
    fn explain(
        &mut self,
        call: &octipus_models::ToolCall,
        error: &mut String,
        route: &str,
        at: usize,
    ) {
        if ErrorClass::of(error) == ErrorClass::InvalidReference
            && let Some(key) = skill_key(&call.name, &call.arguments)
        {
            self.told.entry(key).or_insert(at);
            self.add_route(&call.name, error, route);
        }
    }

    fn add_route(&mut self, name: &str, text: &mut String, route: &str) {
        if skill_tool(name) && !route.is_empty() && !std::mem::replace(&mut self.routed, true) {
            text.push(' ');
            text.push_str(route);
        }
    }
}

/// Stops the agent's pending children when its run ends, however it ends.
struct CancelChildren(Option<Arc<AgentHandle>>);

impl Drop for CancelChildren {
    fn drop(&mut self) {
        if let Some(children) = self.0.as_ref().and_then(|h| h.children()) {
            children.cancel_all("the parent's run ended");
        }
    }
}

/// The children's results for a parent that did not ask for them: each gets
/// 2000 to 12000 characters, together at most half the context window.
fn children_report(collected: &[ChildResult], context_window: usize) -> String {
    let total = (context_window * 3 / 2).clamp(12_000, 48_000);
    let each = (total / collected.len().max(1)).clamp(2_000, 12_000);
    let results: Vec<String> = collected
        .iter()
        .map(|r| {
            let output = r.output.as_deref().unwrap_or("(no output)");
            let mut text: String = output.chars().take(each).collect();
            let left = output.chars().count().saturating_sub(each);
            if left > 0 {
                let _ = write!(text, "\n…[truncated {left} chars]");
            }
            let notes = r.notes.as_deref().filter(|n| !n.is_empty());
            let notes = notes.map(|n| format!("\n(notes: {n})")).unwrap_or_default();
            format!(
                "<child status=\"{}\" node=\"{}\">\n{text}{notes}\n</child>",
                r.status.as_str(),
                r.node_id
            )
        })
        .collect();
    format!(
        "[SYSTEM] {} detached subagent(s) reported, but you did not call collect_children. A collection interrupted by guidance leaves the child running; decide whether to steer_child or handle the change after collection. Their results are below:\n\n{}\n\nWrite ONE unified final answer that merges these results into a single coherent reply for the user. Do NOT reproduce each child separately, label them (\"Child 1…\") or repeat the same point once per child — deduplicate and combine. Include all substantive findings, code and data (the user sees only your reply, not the child output). If the children DISAGREE on any fact, say so and give the differing values. If a child failed or did not finish, say what is missing. Do NOT answer with a meta-summary that merely states you have the results; deliver the actual content.",
        collected.len(),
        results.join("\n\n")
    )
}

impl<M> std::fmt::Debug for Agent<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("model", &self.config.model)
            .field("messages", &self.messages.len())
            .finish_non_exhaustive()
    }
}

impl<M: ChatModel> Agent<M> {
    #[must_use]
    pub fn new(
        model: M,
        config: LoopConfig,
        system_prompt: impl Into<String>,
        tools: Vec<Tool>,
    ) -> Self {
        Self {
            model,
            config,
            system_prompt: system_prompt.into(),
            tools,
            messages: Vec::new(),
            steering: Steering::default(),
            tools_disabled: false,
            billable: 0,
            failures: FailureStreak::default(),
            repeats: RepeatedFailures::default(),
            last_shape: std::sync::Mutex::default(),
            handle: None,
            usage_sink: None,
            tool_sink: None,
            prose_sink: None,
            prompt_context: None,
            turn_media: Vec::new(),
            system_split: None,
            system_slots: 1,
            fallback: None,
            final_tools: Vec::new(),
            turn_from: 0,
            turn_compacted: Vec::new(),
            log: None,
            recovery: None,
        }
    }

    /// Run a call to a tool not in the advertised list through `fallback`
    /// (a registered tool called by name); without it, or when it does not
    /// serve the name, the call answers `Tool not found`.
    #[must_use]
    pub fn with_tool_fallback(mut self, fallback: ToolExecutor) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Tools that are `final`: once one runs, tools are off for the rest of
    /// the run and the next reply is the answer (`ToolExecutor`'s `tool.final`).
    #[must_use]
    pub fn with_final_tools(mut self, names: Vec<String>) -> Self {
        self.final_tools = names;
        self
    }

    /// Send `context` (the composed turn tier: date, alerts, hints) at the
    /// start of the user message instead of appending a date stamp to the
    /// system prompt (`AgentWorker.addSystemMessage` / `addUserMessage`).
    #[must_use]
    pub fn with_prompt_context(mut self, context: impl Into<String>) -> Self {
        self.prompt_context = Some(context.into());
        self
    }

    /// Show the model `media` with the next user message.
    #[must_use]
    pub fn with_turn_media(mut self, media: Vec<Media>) -> Self {
        self.turn_media = media;
        self
    }

    /// Send the static prompt as `shared` then `rest` (a composed turn only).
    #[must_use]
    pub fn with_system_split(mut self, shared: String, rest: String) -> Self {
        self.system_split = Some((shared, rest));
        self
    }

    /// Account every completed loop call through `sink`.
    #[must_use]
    pub fn with_usage_sink(mut self, sink: UsageSink) -> Self {
        self.usage_sink = Some(sink);
        self
    }

    /// Answer invalid calls before they run and stop repeated ones at once;
    /// `route` says how this agent reaches files and commands.
    #[must_use]
    pub fn with_recovery(mut self, route: impl Into<String>) -> Self {
        self.recovery = Some(route.into());
        self.repeats.be_strict();
        self
    }

    /// Hand every tool result to `sink`.
    #[must_use]
    pub fn with_tool_sink(mut self, sink: ToolSink) -> Self {
        self.tool_sink = Some(sink);
        self
    }

    /// Hand what the model writes before its answer to `sink`.
    #[must_use]
    pub fn with_prose_sink(mut self, sink: ProseSink) -> Self {
        self.prose_sink = Some(sink);
        self
    }

    /// Record every model and tool call in `log`.
    #[must_use]
    pub fn with_log(mut self, log: RunLog) -> Self {
        self.log = Some(log);
        self
    }

    /// Report through `handle` and stop when it is stopped.
    #[must_use]
    pub fn with_handle(mut self, handle: Arc<AgentHandle>) -> Self {
        self.handle = Some(handle);
        self
    }

    /// Tokens and streamed text of a completion, through the handle.
    fn report(&self, completion: &Completion) {
        let Some(handle) = &self.handle else {
            return;
        };
        // Node's `accountedTokens`: the reported count, else an estimate.
        handle.add_tokens(if completion.usage.total_tokens > 0 {
            completion.usage.total_tokens
        } else {
            self.request_tokens() as u64
        });
        // Only a root agent streams its text (Node's `onDelta`).
        if handle.context().root && !completion.content.is_empty() {
            handle.text_delta(&completion.content);
        }
        // The model's prose, cut to 1000 UTF-16 units, for post-mortems.
        if !completion.content.trim().is_empty() {
            let units: Vec<u16> = completion.content.encode_utf16().collect();
            handle.emit(
                crate::agent_manager::AgentEventKind::Thought,
                serde_json::json!({
                    "text": String::from_utf16_lossy(&units[..units.len().min(1000)]),
                    "truncated": units.len() > 1000,
                }),
            );
        }
    }

    /// Run `work` unless the handle is stopped first.
    async fn unless_stopped<T>(&self, work: impl Future<Output = T>) -> Result<T, AgentError> {
        let Some(handle) = &self.handle else {
            return Ok(work.await);
        };
        let token = handle.cancelled();
        tokio::select! {
            biased;
            () = token.cancelled() => Err(AgentError::Stopped),
            out = work => Ok(out),
        }
    }

    /// A handle that steers this agent while it runs.
    #[must_use]
    pub fn steering(&self) -> Steering {
        self.steering.clone()
    }

    /// The conversation so far, the current system prompt first.
    #[must_use]
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// The last turn's messages after its user message, without system
    /// messages, compaction or not.
    #[must_use]
    pub fn turn_transcript(&self) -> Vec<Message> {
        self.turn_compacted
            .iter()
            .chain(self.messages.get(self.turn_from..).unwrap_or_default())
            .filter(|m| m.role != Role::System)
            .cloned()
            .collect()
    }

    /// Load earlier turns (after the system prompt slot).
    pub fn load_history(&mut self, history: impl IntoIterator<Item = Message>) {
        self.messages.extend(history);
    }

    fn tool_specs(&self) -> Vec<ToolSpec> {
        if self.tools_disabled {
            return Vec::new();
        }
        self.tools.iter().map(|t| t.spec.clone()).collect()
    }

    /// Node's `estimateRequestTokens`: history plus the advertised schemas.
    fn request_tokens(&self) -> usize {
        let schemas: usize = self
            .tool_specs()
            .iter()
            .map(|t| estimate_tokens(&format!("{}{}{}", t.name, t.description, t.parameters)))
            .sum();
        calculate_total_tokens(&self.messages) + schemas
    }

    async fn compact(&mut self, max_tokens: usize, preserve_recent_count: usize) {
        let opts = CompactionOptions {
            max_tokens,
            preserve_recent_count,
            ..Default::default()
        };
        let model = Logged {
            model: &self.model,
            log: self.log.as_ref(),
        };
        let (messages, removed) =
            compact_messages_with_summary(&self.messages, &opts, &model, &self.config.model).await;
        if removed > 0 {
            tracing::info!(removed, remaining = messages.len(), "Messages compacted");
            // The turn's messages so far stay in its transcript.
            self.turn_compacted
                .extend_from_slice(self.messages.get(self.turn_from..).unwrap_or_default());
            self.messages = messages;
            self.turn_from = self.messages.len();
            // A summary replaces the start of the history: no signed reasoning
            // after it matches its conversation any more.
            strip_signed_reasoning(&mut self.messages);
        }
    }

    /// The turn's system message: the cacheable prompt, then the date stamp
    /// and, when flagged, the security reminder. Replaces the previous turn's.
    fn set_system(&mut self, flags: &[&str]) {
        // A worker spawned without a system prompt sends none (Node's
        // `AgentWorker` adds the system message only for a given prompt).
        if self.system_prompt.is_empty() && self.prompt_context.is_none() {
            return;
        }
        let texts = match (&self.prompt_context, &self.system_split) {
            (Some(_), Some((shared, rest))) => vec![shared.clone(), rest.clone()],
            (Some(_), None) => vec![self.system_prompt.clone()],
            (None, _) => vec![assemble_system_prompt(
                std::slice::from_ref(&self.system_prompt),
                &build_pre_hook_volatile_parts(Utc::now(), "", flags),
            )],
        };
        let lead = self
            .messages
            .iter()
            .take(self.system_slots)
            .take_while(|m| m.role == Role::System)
            .count();
        self.system_slots = texts.len();
        self.messages
            .splice(0..lead, texts.into_iter().map(Message::system));
    }

    fn drain_steering(&mut self) {
        // Context posted meanwhile comes before the guidance (S11).
        if let Some(notes) = self.steering.take_notes() {
            self.messages.push(notes);
        }
        let guidance = self.steering.drain();
        if !guidance.is_empty() {
            tracing::debug!(count = guidance.len(), "Steering messages injected");
            if let Some(handle) = &self.handle {
                handle.steering_read(guidance.len());
            }
            self.repeats.allow_denied();
            self.messages.extend(guidance);
        }
    }

    async fn complete(&self) -> Result<Completion, ClassifiedError> {
        let request = Request {
            model: self.config.model.clone(),
            messages: self.messages.clone(),
            tools: self.tool_specs(),
            ..Request::default()
        };
        self.log_prompt_shape(&request);
        let Some(log) = &self.log else {
            return self.model.complete(&request).await;
        };
        log.request(&request);
        let started = std::time::Instant::now();
        let out = self.model.complete(&request).await;
        log.answer(&request.model, &out, started.elapsed());
        out
    }

    fn log_tool(&self, step: ToolStep<'_>, out: &Result<String, String>) {
        if let Some(log) = &self.log {
            log.tool_call(&ToolStep {
                error: out.as_ref().err().map(|e| ErrorClass::of(e)),
                ..step
            });
        }
    }

    /// One line per model call: estimated tokens by section and the first
    /// part that changed since the previous call (a prompt-cache miss from
    /// there on). Sizes and positions only, never content.
    // ponytail: sections in system, tools, history order, as most chat
    // templates render them; a template that moves tools shifts the offset.
    fn log_prompt_shape(&self, request: &Request) {
        use std::hash::{Hash, Hasher};
        let hash = |s: &str| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            s.hash(&mut h);
            h.finish()
        };
        let leads = request
            .messages
            .iter()
            .take_while(|m| m.role == Role::System)
            .count();
        let mut tools = String::new();
        for t in &request.tools {
            let _ = std::fmt::Write::write_fmt(
                &mut tools,
                format_args!("{}{}{}", t.name, t.description, t.parameters),
            );
        }
        let message = |m: &Message| format!("{:?}{}{:?}", m.role, m.content, m.tool_calls);
        // (label, tokens, hash) in render order.
        let mut parts: Vec<(&str, usize, u64)> = Vec::new();
        for m in &request.messages[..leads] {
            let text = message(m);
            parts.push(("system", estimate_tokens(&m.content), hash(&text)));
        }
        parts.push(("tools", estimate_tokens(&tools), hash(&tools)));
        for m in &request.messages[leads..] {
            let text = message(m);
            parts.push(("history", calculate_total_tokens([m]), hash(&text)));
        }
        let shape: Vec<u64> = parts.iter().map(|p| p.2).collect();
        let previous = std::mem::replace(
            &mut *self
                .last_shape
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            shape.clone(),
        );
        let changed = shape
            .iter()
            .zip(&previous)
            .position(|(a, b)| a != b)
            .or_else(|| (previous.len() > shape.len()).then_some(shape.len()));
        let sum =
            |label: &str| -> usize { parts.iter().filter(|p| p.0 == label).map(|p| p.1).sum() };
        let (changed_part, changed_at) = match changed {
            Some(i) => (
                parts.get(i).map_or("end", |p| p.0),
                parts[..i.min(parts.len())]
                    .iter()
                    .map(|p| p.1)
                    .sum::<usize>(),
            ),
            None => ("none", parts.iter().map(|p| p.1).sum()),
        };
        tracing::info!(
            model = %request.model,
            system_tokens = sum("system"),
            tools_tokens = sum("tools"),
            tools = request.tools.len(),
            history_tokens = sum("history"),
            messages = request.messages.len(),
            first_call = previous.is_empty(),
            changed_part,
            changed_at_tokens = changed_at,
            "agent: prompt shape"
        );
    }

    fn unknown_tool(&self, name: &str, batch: (usize, usize)) -> Result<String, String> {
        // The nearest advertised names, so the next call can be a real one.
        let words: Vec<&str> = name
            .split(['_', '-', '.'])
            .filter(|w| w.len() > 2)
            .collect();
        let near: Vec<&str> = self
            .tools
            .iter()
            .map(|t| t.spec.name.as_str())
            .filter(|n| words.iter().any(|w| n.contains(w)))
            .take(5)
            .collect();
        let out = Err(if near.is_empty() {
            format!("Tool not found: {name}. Call only the tools you were given.")
        } else {
            format!(
                "Tool not found: {name}. Similar tools: {}.",
                near.join(", ")
            )
        });
        // The model made the name up: it may hold anything, and the log holds
        // no content.
        self.log_tool(step("unknown", None, batch, None), &out);
        out
    }

    /// Run every call of `completion`, appending the assistant turn and the
    /// results; returns the error texts of the calls that failed.
    #[allow(clippy::too_many_lines)] // one tool round: dispatch, fork seed, final tools
    async fn run_tools(
        &mut self,
        completion: Completion,
    ) -> Result<(usize, Vec<String>), AgentError> {
        let calls = completion.tool_calls;
        // A fork of this run starts from the request that produced these
        // calls; only a run that can delegate keeps one.
        // ponytail: copies the conversation once per tool round of such a
        // run; keep it behind an Arc shared with `complete` if that shows.
        if let Some(handle) = &self.handle
            && self.tools.iter().any(|t| t.spec.name == "spawn_child")
        {
            handle.set_fork_seed(ForkSeed {
                messages: self.messages.as_slice().into(),
                specs: self.tool_specs().into(),
                model: self.config.model.clone(),
            });
        }
        let mut assistant = Message::assistant(completion.content, calls.clone());
        assistant.reasoning_content = completion.reasoning_content;
        assistant.provider_raw = completion.provider_raw;
        self.messages.push(assistant);
        let role = self.handle.as_ref().map(|h| h.context().role);
        if let Some(handle) = &self.handle {
            for call in &calls {
                handle.tool_call(&call.name, None);
            }
            let snapshot: Vec<Value> = calls.iter().map(tool_events::call_snapshot).collect();
            handle.emit(
                AgentEventKind::Action,
                json!({"role": role, "toolCalls": snapshot}),
            );
        }
        // A `parallelGroup` of spawns runs side by side first, without
        // per-call completion events (Node's `executeParallelSwarmGroups`).
        let mut parallel = tool_events::parallel_spawns(&calls);
        // One that may not run sends the group through the checks below.
        if self.recovery.is_some()
            && parallel.iter().any(|&i| {
                let call = &calls[i];
                self.repeats.refusal(&call.name, &call.arguments).is_some()
                    || self
                        .correction(call, &mut Corrections::default(), i)
                        .is_some()
            })
        {
            parallel.clear();
        }
        let runs: Vec<ToolFuture> = parallel
            .iter()
            .filter_map(|&i| self.dispatch(&calls[i]))
            .collect();
        let mut fanned: Vec<(usize, Result<String, String>)> = if runs.len() == parallel.len() {
            let timed = runs.into_iter().map(|run| async move {
                let started = std::time::Instant::now();
                (run.await, started.elapsed())
            });
            let outs = self
                .unless_stopped(futures_util::future::join_all(timed))
                .await?;
            parallel
                .into_iter()
                .zip(outs)
                .map(|(i, (out, took))| {
                    let call = &calls[i];
                    self.log_tool(
                        step(&call.name, Some(&call.id), (i, calls.len()), Some(took)),
                        &out,
                    );
                    (i, out)
                })
                .collect()
        } else {
            Vec::new()
        };
        if self.recovery.is_some() {
            self.repeats.record_round(
                fanned
                    .iter()
                    .map(|(i, out)| (calls[*i].name.as_str(), &calls[*i].arguments, out)),
            );
        }
        let mut outcomes = Vec::with_capacity(calls.len());
        let mut refused = vec![false; calls.len()];
        let mut corrections = Corrections::default();
        for (i, call) in calls.iter().enumerate() {
            let batch = (i, calls.len());
            if let Some(at) = fanned.iter().position(|(j, _)| *j == i) {
                outcomes.push(fanned.swap_remove(at).1);
                continue;
            }
            if let Some(why) = self.correction(call, &mut corrections, i) {
                refused[i] = true;
                let why = Err(why);
                self.log_tool(step(&call.name, Some(&call.id), batch, None), &why);
                outcomes.push(why);
                continue;
            }
            if let Some(why) = self.repeats.refusal(&call.name, &call.arguments) {
                refused[i] = true;
                // The name may be made up: the log holds no content.
                let why = Err(why);
                self.log_tool(step("repeat", None, batch, None), &why);
                outcomes.push(why);
                continue;
            }
            let out = match self.dispatch(call) {
                Some(run) => {
                    let started = std::time::Instant::now();
                    let mut out = self.unless_stopped(run).await?;
                    let id = Some(call.id.as_str());
                    self.log_tool(step(&call.name, id, batch, Some(started.elapsed())), &out);
                    if self.may_read_again(&call.name, &out)
                        && let Some(run) = self.dispatch(call)
                    {
                        let again = std::time::Instant::now();
                        out = self
                            .unless_stopped(async {
                                tokio::time::sleep(READ_RETRY_DELAY).await;
                                run.await
                            })
                            .await?;
                        self.log_tool(step(&call.name, id, batch, Some(again.elapsed())), &out);
                    }
                    if let (Some(route), Err(e)) = (&self.recovery, &mut out) {
                        corrections.explain(call, e, route, i);
                    }
                    if let Some(handle) = &self.handle {
                        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        handle.emit(
                            AgentEventKind::Action,
                            tool_events::completion(
                                call,
                                role.as_deref().unwrap_or_default(),
                                &out,
                                ms,
                            ),
                        );
                    }
                    out
                }
                None => self.unknown_tool(&call.name, batch),
            };
            // In the order they ran: a denial counts for the rest of the
            // batch, and a write after a failed read allows that read again.
            if self.recovery.is_some() {
                self.repeats
                    .record_round([(call.name.as_str(), &call.arguments, &out)]);
            }
            outcomes.push(out);
        }
        if let Some(handle) = &self.handle {
            let results: Vec<Value> = calls
                .iter()
                .zip(&outcomes)
                .map(|(c, o)| tool_events::observed(c, o))
                .collect();
            handle.emit(AgentEventKind::Observation, json!({"results": results}));
        }
        if self.recovery.is_none() {
            self.repeats.record_round(
                calls
                    .iter()
                    .zip(&outcomes)
                    .zip(refused)
                    .filter(|(_, refused)| !refused)
                    .map(|((call, out), _)| (call.name.as_str(), &call.arguments, out)),
            );
        }
        // A final tool that errored did not finish anything (tool-executor.ts).
        if calls
            .iter()
            .zip(&outcomes)
            .any(|(c, o)| o.is_ok() && self.final_tools.contains(&c.name))
        {
            self.tools_disabled = true;
        }
        let mut errors = Vec::new();
        for (call, result) in calls.iter().zip(outcomes) {
            if let Err(e) = &result {
                errors.push(e.clone());
            }
            let unsaved = match &self.tool_sink {
                Some(sink) => sink(call.id.clone(), call.name.clone(), result.clone()).await,
                None => None,
            };
            let mut content = result.unwrap_or_else(|e| e);
            if let Some(reason) = unsaved {
                let note = format!("Tool error: the result could not be saved ({reason}).");
                errors.push(note.clone());
                content.push_str("\n\n");
                content.push_str(&note);
            }
            self.messages.push(Message::tool_result(call, content));
        }
        Ok((calls.len(), errors))
    }

    /// Why `call` is answered without running (the `recovery` experiment): it
    /// is certain to fail, or an earlier call of the batch had its problem.
    fn correction(
        &self,
        call: &octipus_models::ToolCall,
        corrections: &mut Corrections,
        at: usize,
    ) -> Option<String> {
        let route = self.recovery.as_ref()?;
        if let Some(first) = corrections.seen(call) {
            return Some(same_problem(first));
        }
        let spec = &self.tools.iter().find(|t| t.spec.name == call.name)?.spec;
        let why = invalid_call(call, spec)?;
        Some(corrections.invalid(call, &why, route, at))
    }

    /// One more try, without the model, for a read that failed for a reason
    /// that may pass. Nothing that changes anything is ever run again.
    fn may_read_again(&self, name: &str, out: &Result<String, String>) -> bool {
        self.recovery.is_some()
            && safe_read(name)
            && out
                .as_ref()
                .is_err_and(|e| ErrorClass::of(e) == ErrorClass::Transient)
    }

    /// The run of `call`: an advertised tool, else the fallback's; `None`
    /// when neither serves the name.
    fn dispatch(&self, call: &octipus_models::ToolCall) -> Option<ToolFuture> {
        use tracing::Instrument as _;
        let run = match self.tools.iter().find(|t| t.spec.name == call.name) {
            Some(tool) => Some((tool.run)(call.arguments.clone())),
            None => self
                .fallback
                .as_ref()
                .and_then(|f| f(&call.name, call.arguments.clone())),
        }?;
        // `execute_tool <name>`: its model calls and child agents nest under it.
        let (agent_id, role) = self
            .handle
            .as_ref()
            .map(|h| (h.id(), h.context().role))
            .unwrap_or_default();
        let span = octipus_core::telemetry::execute_tool(
            &call.name,
            Some(call.id.as_str()).filter(|id| !id.is_empty()),
            None,
            &agent_id,
            &role,
        );
        if span.is_disabled() {
            return Some(run);
        }
        Some(Box::pin(async move {
            let out = run.instrument(span.clone()).await;
            if out.is_err() {
                octipus_core::telemetry::fail(&span, "ToolError");
            }
            out
        }))
    }

    /// Whether the request with its thinking nears the window: a server that
    /// gets the thinking back counts it, and the other estimates do not.
    fn thinking_fills_window(&self) -> bool {
        let thinking: usize = self
            .messages
            .iter()
            .filter_map(|m| m.reasoning_content.as_deref())
            .map(estimate_tokens)
            .sum();
        thinking > 0
            && self.request_tokens() + thinking
                > fraction(self.config.context_window, THINKING_FILL)
    }

    /// Blanks the thinking of all but the newest step. Blank, not gone: some
    /// providers refuse a tool call without the field.
    fn forget_old_thinking(&mut self) {
        let newest = self
            .messages
            .iter()
            .rposition(|m| m.role == Role::Assistant);
        for (i, m) in self.messages.iter_mut().enumerate() {
            if Some(i) != newest && m.reasoning_content.is_some() {
                m.reasoning_content = Some(" ".into());
            }
        }
    }

    /// Old thinking, tool-output truncation, then proactive and regular
    /// compaction.
    async fn make_room(&mut self) {
        if self.thinking_fills_window() {
            self.forget_old_thinking();
        }
        let window = self.config.context_window;
        if should_compact_tool_outputs(self.request_tokens(), window) {
            let cut =
                truncate_oldest_tool_outputs(&mut self.messages, self.config.tool_output_soft_cap);
            if cut > 0 {
                tracing::info!(cut, "Incremental tool-output compaction (soft cap)");
            }
        }
        if self.request_tokens() > AUTO_COMPACT_TOKENS.min(fraction(window, AUTO_COMPACT_FILL))
            && self.messages.len() > 10
        {
            self.compact(fraction(window, 0.6), 10).await;
        }
        self.compact(fraction(window, 0.8), 20).await;
    }

    /// The pre-flight budget check: refuse a call that would cross the cap.
    fn check_budget(&self) -> Result<(), AgentError> {
        let cap = self.config.max_token_budget;
        let projected = self.billable + self.request_tokens() as u64;
        if cap > 0 && projected >= cap {
            return Err(AgentError::BudgetExceeded {
                used: self.billable,
                projected,
                cap,
            });
        }
        Ok(())
    }

    /// One model call with Node's recoveries: a dead endpoint fails at once,
    /// a context overflow is compacted, a transient error is retried with
    /// backoff. `None` means "go round the loop again".
    async fn call_model(&mut self, retries: &mut u32) -> Result<Option<Completion>, AgentError> {
        if let Some(handle) = &self.handle {
            handle.emit(
                crate::agent_manager::AgentEventKind::Thought,
                serde_json::json!({"model": self.config.model, "messageCount": self.messages.len()}),
            );
        }
        match self.unless_stopped(self.complete()).await? {
            Ok(c) => Ok(Some(c)),
            Err(e) if is_fatal_connection(&e) => Err(e.into()),
            Err(e) if is_context_overflow(&e) => {
                tracing::warn!("Context window exceeded, compacting aggressively and retrying");
                self.forget_old_thinking();
                truncate_tool_outputs_for_overflow(&mut self.messages);
                self.compact(fraction(self.config.context_window, 0.5), 6)
                    .await;
                // Both rewrites edit earlier turns: no signed reasoning stays.
                strip_signed_reasoning(&mut self.messages);
                Ok(None)
            }
            Err(e) if is_transient(&e) && *retries < MAX_TRANSIENT_RETRIES => {
                *retries += 1;
                tracing::warn!(error = %e, retries = *retries, "Transient LLM error, retrying after delay");
                tokio::time::sleep(self.config.retry_backoff * 2u32.pow(*retries - 1)).await;
                // A malformed assistant turn caused the parse error.
                if self
                    .messages
                    .last()
                    .is_some_and(|m| m.role == Role::Assistant)
                {
                    self.messages.pop();
                    if self.messages.len() < self.turn_from {
                        self.turn_from = self.messages.len();
                        self.turn_compacted.pop();
                    }
                }
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The children this agent started in the background, while some of them
    /// are not collected.
    fn pending_children(&self) -> Option<Arc<DetachedChildren>> {
        let children = self.handle.as_ref()?.children()?;
        (children.count() > 0).then_some(children)
    }

    /// Wait for `children`, until they end or guidance arrives.
    async fn collect_children(
        &self,
        children: &DetachedChildren,
    ) -> Result<Vec<ChildResult>, AgentError> {
        tracing::warn!(
            pending = children.count(),
            "Collecting the children that the agent did not collect before it answered"
        );
        if let Some(handle) = &self.handle {
            handle.set_blocked(true);
        }
        let collected = self
            .unless_stopped(async {
                let collect = children.collect_before_answer();
                tokio::pin!(collect);
                tokio::select! {
                    biased;
                    out = &mut collect => out,
                    () = self.steering.arrived() => {
                        children.interrupt_waits();
                        collect.await
                    }
                }
            })
            .await;
        if let Some(handle) = &self.handle {
            handle.set_blocked(false);
        }
        collected
    }

    /// Give `text`, which is not going to be the answer, to the prose sink.
    async fn hand_on(&self, text: &str) {
        if !text.trim().is_empty()
            && let (Some(sink), Some(handle)) = (&self.prose_sink, &self.handle)
        {
            sink(handle.id(), text.to_owned()).await;
        }
    }

    /// Node's forgotten-collect step: the agent answered while children it
    /// had started were pending. Their results go to the model, which answers
    /// once more. False when there are children left to wait for: guidance
    /// ended the wait, or the new answer started some. Those that ran out of
    /// time are not waited for again.
    async fn merge_children(
        &mut self,
        children: &DetachedChildren,
        progress: &mut Progress,
        done: &mut RunOutcome,
    ) -> Result<bool, AgentError> {
        let collected = self.collect_children(children).await?;
        let interrupted = self.steering.pending();
        if collected.is_empty() {
            return Ok(!interrupted);
        }
        self.messages.push(Message::user(children_report(
            &collected,
            self.config.context_window,
        )));
        match self.answer(progress, &done.guard_flags).await {
            Ok(merged) if !merged.empty && !merged.text.trim().is_empty() => {
                // An answer to a new message need not cover the one before.
                if interrupted {
                    self.hand_on(&done.text).await;
                }
                *done = merged;
                progress.unmerged = false;
            }
            Ok(_) => progress.unmerged = true,
            Err(AgentError::Stopped) => return Err(AgentError::Stopped),
            Err(e) => {
                tracing::error!(error = %e, "The turn that merges the children's results failed; answering without it");
                progress.unmerged = true;
            }
        }
        if interrupted {
            // The answer is about the guidance now.
            progress.reported.clear();
            progress.unmerged = false;
        } else {
            let results = collected.iter().filter_map(|r| r.output.as_deref());
            let results = results.map(str::trim).filter(|t| !t.is_empty());
            progress.reported.extend(results.map(str::to_owned));
        }
        let late = collected.iter().any(|r| r.status == ChildStatus::Timeout);
        Ok(!interrupted && (late || children.count() == 0))
    }

    /// Whether the run may end now: no guidance waits. The queue closes with
    /// the answer, but not while children are pending: guidance sent during
    /// the wait for them still counts.
    fn may_end(&self) -> bool {
        if self.pending_children().is_some() {
            return !self.steering.pending();
        }
        self.steering.close_if_empty()
    }

    /// One turn for `user_message`.
    ///
    /// # Errors
    /// A model error that is neither a context overflow nor a transient
    /// failure within its retries, or a call that would cross the token budget.
    pub async fn run(&mut self, user_message: &str) -> Result<RunOutcome, AgentError> {
        // A kept agent's next message is a new run: no stale streak or refusals.
        self.failures.reset();
        self.repeats.clear();
        let guard = guard_input(user_message);
        if guard.action == GuardAction::Block {
            tracing::warn!(flags = ?guard.flags, "Input guard blocked message");
            let text = block_response(guard.block_reason.unwrap_or_default());
            self.messages.push(Message::user(user_message));
            self.turn_from = self.messages.len();
            self.turn_compacted.clear();
            self.messages
                .push(Message::assistant(text.clone(), Vec::new()));
            return Ok(RunOutcome {
                text,
                end: RunEnd::Blocked,
                iterations: 0,
                guard_flags: guard.flags,
                output_replaced: None,
                billable_tokens: 0,
                empty: false,
                answer_tokens: 0,
            });
        }
        self.set_system(&guard.flags);
        let content = match self.prompt_context.as_deref().map(crate::text::js_trim) {
            Some(context) if !context.is_empty() => format!("{context}\n\n{user_message}"),
            _ => user_message.to_owned(),
        };
        let mut message = Message::user(content);
        message.media = std::mem::take(&mut self.turn_media);
        self.messages.push(message);
        self.turn_from = self.messages.len();
        self.turn_compacted.clear();

        self.steering.open();
        // However the run ends: nobody can collect its children any more.
        let _children = CancelChildren(self.handle.clone());
        let mut progress = Progress {
            max_iterations: self.config.max_iterations,
            iteration: 0,
            reported: Vec::new(),
            unmerged: false,
        };
        let mut done = self.answer(&mut progress, &guard.flags).await?;
        let mut merged = false;
        loop {
            if let Some(children) = self.pending_children().filter(|_| !merged) {
                merged = self
                    .merge_children(&children, &mut progress, &mut done)
                    .await?;
            } else if self.steering.close_if_empty() {
                done.text = ensure_child_relay(
                    &done.text,
                    &progress.reported.join("\n\n"),
                    !progress.unmerged,
                );
                done.empty = done.empty && progress.reported.is_empty();
                done.iterations = progress.iteration;
                done.billable_tokens = self.billable;
                return Ok(done);
            } else {
                merged = false;
                progress.reported.clear();
                progress.unmerged = false;
                self.hand_on(&done.text).await;
                done = self.answer(&mut progress, &guard.flags).await?;
            }
        }
    }

    /// Node's `loop()`: model calls and their tools until the model answers in
    /// text or the iterations are spent.
    #[allow(clippy::too_many_lines)] // one port of `AgentWorker.loop`
    async fn answer(
        &mut self,
        progress: &mut Progress,
        flags: &[&'static str],
    ) -> Result<RunOutcome, AgentError> {
        let outcome = |text: String, end, iterations, billable, replaced| RunOutcome {
            text,
            end,
            iterations,
            guard_flags: flags.to_vec(),
            output_replaced: replaced,
            billable_tokens: billable,
            empty: false,
            answer_tokens: 0,
        };
        let Progress {
            max_iterations,
            iteration,
            ..
        } = progress;
        let mut retries = 0;
        loop {
            *max_iterations = max_iterations.saturating_add(self.steering.take_grants());
            if *iteration >= *max_iterations {
                // Guidance that just arrived brought an iteration with it.
                if !self.may_end() {
                    continue;
                }
                let text = self.finalize_gracefully().await;
                return Ok(outcome(
                    text,
                    RunEnd::IterationLimit,
                    *iteration,
                    self.billable,
                    None,
                ));
            }
            if self
                .handle
                .as_ref()
                .is_some_and(|h| h.cancelled().is_cancelled())
            {
                return Err(AgentError::Stopped);
            }
            self.drain_steering();
            *iteration += 1;
            if let Some(handle) = &self.handle {
                handle.next_iteration();
            }

            self.make_room().await;
            self.check_budget()?;

            let Some(completion) = self.call_model(&mut retries).await? else {
                continue;
            };
            retries = 0;
            self.report(&completion);
            // ponytail: loop calls only; the graceful-finalize and compaction
            // calls are not accounted yet (Node accounts every provider call).
            if let Some(sink) = &self.usage_sink {
                sink(ModelCall {
                    iteration: *iteration,
                    usage: completion.usage.clone(),
                    model: completion.model.clone(),
                    request_id: completion.request_id.clone(),
                })
                .await;
            }
            let spent = if completion.usage.total_tokens > 0 {
                billable_tokens(&completion.usage)
            } else {
                (self.request_tokens() + estimate_tokens(&completion.content)) as u64
            };
            self.billable += spent;
            if let Some(handle) = &self.handle {
                handle.set_billable_tokens(self.billable);
            }

            let calls = !completion.tool_calls.is_empty() && !self.tools_disabled;
            if calls || self.steering.pending() {
                self.hand_on(&completion.content).await;
            }
            // Replan before acting on a reply chosen without the new guidance.
            if self.steering.pending() {
                continue;
            }
            if calls {
                let (calls, errors) = self.run_tools(completion).await?;
                if let Some(handle) = &self.handle {
                    let shown = crate::shown_media::take(&handle.id());
                    if !shown.is_empty() {
                        self.messages.push(crate::shown_media::message(shown));
                    }
                }
                match self.failures.record(calls, &errors) {
                    StreakVerdict::None => {}
                    // In the tool result, not a new user message: a chat
                    // template that renders tools before the last user
                    // message would move them, and the prompt cache with them.
                    StreakVerdict::Nudge(text) => match self.messages.last_mut() {
                        Some(last) if last.role == Role::Tool => {
                            last.content.push_str("\n\n");
                            last.content.push_str(&text);
                        }
                        _ => self.messages.push(Message::user(text)),
                    },
                    StreakVerdict::Stop(text) => {
                        self.tools_disabled = true;
                        self.messages.push(Message::user(text));
                    }
                }
                continue;
            }
            if !self.may_end() {
                continue;
            }

            let empty = completion.content.is_empty();
            let raw = if empty {
                NO_RESPONSE
            } else {
                completion.content.as_str()
            };
            let guarded = guard_output(raw, flags);
            let text = strip_swarm_scaffolding(&guarded.response);
            self.messages
                .push(Message::assistant(text.clone(), Vec::new()));
            let end = if self.failures.gave_up() {
                RunEnd::GaveUp
            } else {
                RunEnd::Answered
            };
            let done = outcome(text, end, *iteration, self.billable, guarded.replaced);
            return Ok(RunOutcome {
                empty,
                answer_tokens: spent,
                ..done
            });
        }
    }

    /// Node's `finalizeGracefully('iteration_limit')`: tools off, one more
    /// call for a plain-text account; never fails.
    async fn finalize_gracefully(&mut self) -> String {
        const REASON: &str = "iteration budget reached";
        tracing::warn!("Graceful exit — running final no-tools summary turn");
        self.tools_disabled = true;
        self.messages.push(Message::user(format!(
            "[SYSTEM] You have reached your {REASON}. Do NOT call any tools. In plain text, summarize what you accomplished and what remains unfinished, using the information already gathered. This is your final answer."
        )));
        match self.complete().await {
            Ok(c) if !c.content.trim().is_empty() => return c.content.trim().to_owned(),
            Ok(_) => {}
            Err(e) => {
                tracing::error!(error = %e, "Graceful summary turn failed — falling back to deterministic recap");
            }
        }
        // ponytail: Node unwraps untrusted envelopes in this recap; envelopes
        // arrive with the tool executor item.
        match self
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Tool && !m.content.is_empty())
        {
            Some(tool) => format!(
                "I reached my {REASON} before fully finishing. Here is where things stand based on the work so far:\n\n{}",
                tool.content
            ),
            None => format!(
                "I reached my {REASON} before fully finishing the task. Some steps may remain incomplete — let me know if you'd like me to continue."
            ),
        }
    }
}
