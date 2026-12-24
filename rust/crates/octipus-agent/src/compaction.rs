//! History compaction: `src/core/context-compaction.ts` and the agent-loop
//! half of `src/utils/context-compaction.ts`.
//!
//! Two mechanisms, as in Node: the oldest large tool outputs are cut once the
//! request nears the window ([`truncate_oldest_tool_outputs`]), and older
//! history is replaced by a model-written summary
//! ([`compact_messages_with_summary`]). Tool-call/result groups are atomic.

use std::sync::LazyLock;

use futures_util::future::join_all;
use octipus_models::{Message, Request, Role, estimate_tokens, is_anthropic_family};
use regex::Regex;
use serde_json::{Value, json};

use crate::envelope::truncate_keeping_envelope;
use crate::model::ChatModel;
use crate::text::{js_len, js_slice};

/// Default soft cap on full tool-result messages kept in context.
pub const DEFAULT_TOOL_OUTPUT_SOFT_CAP: usize = 10;
/// Share of the window in use before the soft cap is applied.
pub const TOOL_OUTPUT_COMPACTION_FILL: f64 = 0.5;
/// Request size past which older history is summarised, whatever the window.
pub const AUTO_COMPACT_TOKENS: usize = 100_000;
/// Fraction of the window at which older history is summarised.
pub const AUTO_COMPACT_FILL: f64 = 0.8;
/// Bounds of the summary's output budget.
pub const SUMMARY_MIN_TOKENS: usize = 1_024;
pub const SUMMARY_MAX_TOKENS: usize = 6_000;
/// Max chars kept per truncated tool output.
const TOOL_OUTPUT_TRUNCATE_CHARS: usize = 2000;
const TOOL_OUTPUT_TRUNCATED_MARKER: &str =
    "\n\n[... older tool output truncated to keep context small]";
/// Marker of the reactive (context overflow) truncation.
pub const CONTEXT_OVERFLOW_TRUNCATED_MARKER: &str =
    "\n\n[... truncated due to context window limit]";
/// A single summariser pass reads at most this many characters.
const SUMMARY_INPUT_CHARS: usize = 8000;
const MAX_MAP_CHUNKS: usize = 8;

/// The checkpoint's sections (Node's `SUMMARY_STRUCTURE`).
pub const SUMMARY_STRUCTURE: &str =
    "Use these sections, each as a short list; omit a section only if it has nothing:
1. What the user asked for — the goal and every request, in the user's own words where they matter
2. Constraints and preferences the user stated
3. Key decisions made, and why
4. What was accomplished — with exact file paths, commands, ids and results
5. Errors hit and how they were resolved (or not)
6. What's still pending or in progress — the next concrete step
7. Critical context — facts, values or identifiers the work cannot continue without";

const SUMMARIZER_SYSTEM: &str = "You are a conversation summarizer. Produce a concise factual summary. Do not continue the conversation. Focus on decisions, actions, and outcomes.";
const MAP_SYSTEM: &str = "Summarize this conversation excerpt in a few factual sentences (decisions, actions, outcomes). Do not continue the conversation.";

/// Files the compacted messages read, wrote and edited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileOperations {
    pub read: Vec<String>,
    pub written: Vec<String>,
    pub edited: Vec<String>,
}

fn joined_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}

/// `JSON.stringify(toolCalls)` of Node's `{ id, name, arguments }`.
fn tool_calls_json(msg: &Message) -> String {
    let calls: Vec<Value> = msg
        .tool_calls
        .iter()
        .map(|c| json!({ "id": c.id, "name": c.name, "arguments": c.arguments }))
        .collect();
    octipus_models::js::stringify(&Value::Array(calls))
}

/// A conversation as text the summariser cannot "continue".
#[must_use]
pub fn serialize_conversation(messages: &[Message]) -> String {
    messages
        .iter()
        .map(|m| {
            let role = m.role.as_str().to_uppercase();
            let calls = if m.tool_calls.is_empty() {
                String::new()
            } else {
                format!("\nTool calls: {}", tool_calls_json(m))
            };
            let tool = if m.role == Role::Tool {
                let label = m
                    .name
                    .as_deref()
                    .or(m.tool_call_id.as_deref())
                    .unwrap_or("result");
                format!(" ({label})")
            } else {
                String::new()
            };
            format!("[{role}{tool}]: {}{calls}", m.content)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

static FILE_OP_PATTERNS: LazyLock<Option<[Regex; 3]>> = LazyLock::new(|| {
    Some([
        Regex::new(r"(?i)Read file:?\s*([^\n]+)").ok()?,
        Regex::new(r"(?i)(?:Wrote|Created|Written to):?\s*([^\n]+)").ok()?,
        Regex::new(r"(?i)(?:Edited|Modified|Updated):?\s*([^\n]+)").ok()?,
    ])
});

/// File operations tool results report (`Read file: x`, `Wrote x`, ...).
#[must_use]
pub fn extract_file_operations(messages: &[Message]) -> FileOperations {
    let mut ops = FileOperations::default();
    let Some(patterns) = FILE_OP_PATTERNS.as_ref() else {
        return ops;
    };
    for msg in messages.iter().filter(|m| m.role == Role::Tool) {
        for (pattern, bucket) in
            patterns
                .iter()
                .zip([&mut ops.read, &mut ops.written, &mut ops.edited])
        {
            for caps in pattern.captures_iter(&msg.content) {
                let path = caps.get(1).map_or("", |m| m.as_str()).trim().to_owned();
                if !bucket.contains(&path) {
                    bucket.push(path);
                }
            }
        }
    }
    ops
}

/// Length guidance sized to the history being replaced.
#[must_use]
pub fn summary_length_guidance(budget_tokens: Option<usize>) -> String {
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let words = (budget_tokens.unwrap_or(700) as f64 * 0.7).round() as i64;
    format!("Be complete but dense: at most about {words} words. Write facts, not a conversation.")
}

/// Options of [`build_summarization_prompt`].
#[derive(Debug, Clone, Default)]
pub struct SummarizationPromptOptions<'a> {
    pub budget_tokens: Option<usize>,
    /// The previous pass's summary, folded into the new one.
    pub previous_summary: Option<&'a str>,
    /// `/compact <instructions>`.
    pub user_instructions: Option<&'a str>,
}

/// Node's `buildSummarizationPrompt`.
#[must_use]
pub fn build_summarization_prompt(
    serialized: &str,
    ops: &FileOperations,
    options: &SummarizationPromptOptions<'_>,
) -> String {
    let mut sections = vec![format!(
        "Summarize the following conversation between a user and an AI assistant.\n{SUMMARY_STRUCTURE}"
    )];
    if let Some(i) = options
        .user_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sections.push(format!(
            "User instructions for this summary (apply alongside the standard focus):\n{i}"
        ));
    }
    if let Some(p) = options
        .previous_summary
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sections.push(format!("Previous summary (already covers earlier history — fold this into the new summary, do not repeat it verbatim and do not lose important facts from it):\n---\n{p}\n---"));
    }
    sections.push(format!(
        "Cumulative file activity across the whole session:\n- Files read: {}\n- Files written: {}\n- Files edited: {}",
        joined_or_none(&ops.read),
        joined_or_none(&ops.written),
        joined_or_none(&ops.edited)
    ));
    sections.push(format!(
        "{}\n\n---\n{serialized}\n---\n\nSummary:",
        summary_length_guidance(options.budget_tokens)
    ));
    sections.join("\n\n")
}

/// What one image costs a request, roughly (`IMAGE_TOKENS`): providers bill
/// by size, and the model-ready copy is at most 2048 px.
const IMAGE_TOKENS: usize = 1500;

/// What one page of a PDF costs a request, roughly: Claude bills its text and
/// a picture of it, Gemini less.
pub const PDF_PAGE_TOKENS: usize = 2500;

/// What `media` costs a request that sends it.
fn media_tokens(media: &[octipus_models::Media]) -> usize {
    media
        .iter()
        .map(|m| match m.pages {
            Some(pages) => {
                usize::try_from(pages).unwrap_or(usize::MAX / PDF_PAGE_TOKENS) * PDF_PAGE_TOKENS
            }
            None => IMAGE_TOKENS,
        })
        .sum()
}

/// How many of the newest messages with images or files are sent with them
/// (`media.replayRecentImages`'s default); an older one is a line of text.
pub const REPLAY_RECENT_IMAGES: usize = 3;

/// Node's `calculateTotalTokens`: the text, and the images and files a request replays.
#[must_use]
pub fn calculate_total_tokens<'a>(messages: impl IntoIterator<Item = &'a Message>) -> usize {
    let mut files = Vec::new();
    let text: usize = messages
        .into_iter()
        .inspect(|m| {
            if !m.media.is_empty() {
                files.push(media_tokens(&m.media));
            }
        })
        .map(|m| {
            let calls = if m.tool_calls.is_empty() {
                0
            } else {
                estimate_tokens(&tool_calls_json(m))
            };
            estimate_tokens(&m.content) + calls
        })
        .sum();
    let shown: usize = files.iter().rev().take(REPLAY_RECENT_IMAGES).sum();
    text + shown
}

/// The summary's output budget: a fifth of what it replaces, within bounds.
#[must_use]
pub fn summary_budget_tokens(removed: &[Message]) -> usize {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let fifth = (calculate_total_tokens(removed) as f64 * 0.2).round() as usize;
    fifth.clamp(SUMMARY_MIN_TOKENS, SUMMARY_MAX_TOKENS)
}

/// Whether the request is close enough to the window to cut old tool outputs.
#[must_use]
pub fn should_compact_tool_outputs(estimated_tokens: usize, context_window: usize) -> bool {
    #[allow(clippy::cast_precision_loss)]
    let limit = context_window as f64 * TOOL_OUTPUT_COMPACTION_FILL;
    #[allow(clippy::cast_precision_loss)]
    let used = estimated_tokens as f64;
    context_window == 0 || used > limit
}

fn already_truncated(content: &str) -> bool {
    content.ends_with(TOOL_OUTPUT_TRUNCATED_MARKER)
        || content.ends_with(CONTEXT_OVERFLOW_TRUNCATED_MARKER)
}

/// Node's `truncateOldestToolOutputs`: once a large output falls outside the
/// newest `soft_cap` tool results, every large output older than the newest
/// `soft_cap / 2` is cut. Returns how many were cut; idempotent.
pub fn truncate_oldest_tool_outputs(messages: &mut [Message], soft_cap: usize) -> usize {
    let keep_full = (soft_cap / 2).max(1).min(soft_cap);
    let tools: Vec<usize> = (0..messages.len())
        .filter(|&i| messages[i].role == Role::Tool)
        .collect();
    if tools.len() <= soft_cap {
        return 0;
    }
    let truncatable = |m: &Message| {
        js_len(&m.content) > TOOL_OUTPUT_TRUNCATE_CHARS && !already_truncated(&m.content)
    };
    if !tools[..tools.len() - soft_cap]
        .iter()
        .any(|&i| truncatable(&messages[i]))
    {
        return 0;
    }
    let mut cut = 0;
    let mut first_changed = None;
    for &i in &tools[..tools.len() - keep_full] {
        if truncatable(&messages[i]) {
            messages[i].content = truncate_keeping_envelope(
                &messages[i].content,
                TOOL_OUTPUT_TRUNCATE_CHARS,
                TOOL_OUTPUT_TRUNCATED_MARKER,
            );
            first_changed.get_or_insert(i);
            cut += 1;
        }
    }
    // Signed reasoning after the rewritten output no longer matches its
    // conversation; replayed, Claude would reject the request.
    if let Some(from) = first_changed {
        strip_signed_reasoning(&mut messages[from..]);
    }
    cut
}

/// Node's `stripSignedReasoning`: drop provider-signed reasoning from
/// `messages` (pass the slice from the first edited message on).
///
/// Claude thinking blocks (native `anthropicContent`, or the
/// `reasoning_details`/`reasoning` `OpenRouter` relays for a Claude model) are
/// bound to the exact conversation before them; after an edit to an earlier
/// turn the API rejects them. Gemini thought signatures and `DeepSeek` reasoning
/// must keep travelling with their tool calls, so they stay.
pub fn strip_signed_reasoning(messages: &mut [Message]) {
    for m in messages {
        if m.provider_raw.as_mut().is_some_and(strip_signed_raw) {
            m.provider_raw = None;
        }
    }
}

/// [`strip_signed_reasoning`] of one `providerRaw`: `true` when what is left
/// is nothing but `openrouterModel` (the payload is then dropped).
pub(crate) fn strip_signed_raw(raw: &mut serde_json::Map<String, Value>) -> bool {
    let mut changed = false;
    if let Some(Value::Array(blocks)) = raw.get_mut("anthropicContent") {
        let before = blocks.len();
        blocks.retain(|b| {
            !matches!(
                b.get("type").and_then(Value::as_str),
                Some("thinking" | "redacted_thinking")
            )
        });
        if blocks.len() != before {
            changed = true;
            if blocks.is_empty() {
                raw.remove("anthropicContent");
            }
        }
    }
    if raw
        .get("openrouterModel")
        .and_then(Value::as_str)
        .is_some_and(is_anthropic_family)
        && (raw.contains_key("reasoning_details") || raw.contains_key("reasoning"))
    {
        raw.remove("reasoning_details");
        raw.remove("reasoning");
        changed = true;
    }
    changed && raw.keys().all(|k| k == "openrouterModel")
}

/// The reactive cut after a context-overflow error: every tool output over
/// 2000 characters.
pub fn truncate_tool_outputs_for_overflow(messages: &mut [Message]) {
    for m in messages.iter_mut().filter(|m| m.role == Role::Tool) {
        if js_len(&m.content) > TOOL_OUTPUT_TRUNCATE_CHARS {
            m.content = truncate_keeping_envelope(
                &m.content,
                TOOL_OUTPUT_TRUNCATE_CHARS,
                CONTEXT_OVERFLOW_TRUNCATED_MARKER,
            );
        }
    }
}

/// Node's `CompactionOptions`; `0` means "default", as `||` did.
#[derive(Debug, Clone, Copy)]
pub struct CompactionOptions {
    pub max_messages: usize,
    pub max_tokens: usize,
    pub preserve_system_messages: bool,
    pub preserve_recent_count: usize,
}

impl Default for CompactionOptions {
    fn default() -> Self {
        Self {
            max_messages: 100,
            max_tokens: 32_000,
            preserve_system_messages: true,
            preserve_recent_count: 10,
        }
    }
}

const fn or_default(v: usize, d: usize) -> usize {
    if v == 0 { d } else { v }
}

/// Indices of the messages `compactMessages` keeps, in output order, or
/// `None` when nothing has to go.
fn compaction_plan(messages: &[Message], opts: &CompactionOptions) -> Option<Vec<usize>> {
    let max_tokens = or_default(opts.max_tokens, 32_000);
    if messages.len() <= or_default(opts.max_messages, 100)
        && calculate_total_tokens(messages) <= max_tokens
    {
        return None;
    }
    let tokens = |idx: &[usize]| calculate_total_tokens(idx.iter().map(|&i| &messages[i]));
    let (system, other): (Vec<usize>, Vec<usize>) = (0..messages.len())
        .partition(|&i| opts.preserve_system_messages && messages[i].role == Role::System);

    // Atomic blocks: an assistant turn and the tool results that follow it.
    let mut blocks: Vec<Vec<usize>> = Vec::new();
    for &i in &other {
        match blocks.last_mut() {
            Some(block) if messages[i].role == Role::Tool => block.push(i),
            _ => blocks.push(vec![i]),
        }
    }

    let recent_count = or_default(opts.preserve_recent_count, 10);
    let mut split = blocks.len();
    let mut counted = 0;
    for i in (0..blocks.len()).rev() {
        counted += blocks[i].len();
        if counted >= recent_count {
            split = i;
            break;
        }
    }
    let recent: Vec<usize> = blocks[split..].concat();
    #[allow(clippy::cast_possible_wrap)]
    let remaining = max_tokens as i64 - tokens(&system) as i64 - tokens(&recent) as i64;

    let mut kept_older: Vec<usize> = Vec::new();
    let mut used: i64 = 0;
    for block in blocks[..split].iter().rev() {
        #[allow(clippy::cast_possible_wrap)]
        let cost = tokens(block) as i64;
        if used + cost > remaining {
            break;
        }
        kept_older.splice(0..0, block.iter().copied());
        used += cost;
    }
    let mut retained = kept_older;
    retained.extend(recent);

    // A window opening on an assistant turn keeps the user turn before it
    // as an anchor (Gemini rejects a leading function-call turn).
    if let Some(&first) = retained.first()
        && messages[first].role == Role::Assistant
        && let Some(pos) = other.iter().position(|&i| i == first)
        && let Some(&anchor) = other[..pos]
            .iter()
            .rev()
            .find(|&&i| messages[i].role == Role::User)
    {
        #[allow(clippy::cast_possible_wrap)]
        if tokens(&[anchor]) as i64 <= (remaining - used).max(0) {
            retained.insert(0, anchor);
        }
    }

    let mut plan = system;
    plan.extend(retained);
    Some(plan)
}

/// Node's `compactMessages`: drop the oldest blocks until history fits.
#[must_use]
pub fn compact_messages(messages: &[Message], opts: &CompactionOptions) -> (Vec<Message>, usize) {
    match compaction_plan(messages, opts) {
        None => (messages.to_vec(), 0),
        Some(plan) => {
            let removed = messages.len() - plan.len();
            (
                plan.into_iter().map(|i| messages[i].clone()).collect(),
                removed,
            )
        }
    }
}

/// Node's `createSummaryMessage`: the keyword fallback when no model summary
/// could be had.
#[must_use]
pub fn create_summary_message(removed: &[Message]) -> Message {
    let count = |r: Role| removed.iter().filter(|m| m.role == r).count();
    // Node collects every distinct word, then keeps the first ten; stopping
    // at ten gives the same list without the quadratic scan of the rest.
    let mut topics: Vec<String> = Vec::new();
    for m in removed {
        for word in m.content.to_lowercase().split_whitespace() {
            if topics.len() == 10 {
                break;
            }
            if js_len(word) > 5
                && ![
                    "which", "where", "there", "their", "would", "could", "should",
                ]
                .contains(&word)
                && !topics.iter().any(|t| t == word)
            {
                topics.push(word.to_owned());
            }
        }
    }
    Message::system(format!(
        "[Context Summary: {} earlier messages were compacted. They included {} user messages, {} assistant responses, and {} tool interactions. Key topics: {}]",
        removed.len(),
        count(Role::User),
        count(Role::Assistant),
        count(Role::Tool),
        topics.join(", ")
    ))
}

/// The summary message with its file-operations appendix.
fn summary_message(text: &str, removed: usize, ops: &FileOperations) -> Message {
    let section = [
        ("Files read", &ops.read),
        ("Files written", &ops.written),
        ("Files edited", &ops.edited),
    ]
    .iter()
    .filter(|(_, v)| !v.is_empty())
    .map(|(label, v)| format!("{label}: {}", v.join(", ")))
    .collect::<Vec<_>>()
    .join("\n");
    let tail = if section.is_empty() {
        String::new()
    } else {
        format!("\n\n{section}")
    };
    Message::system(format!(
        "[Context Summary - {removed} earlier messages compacted]\n\n{text}{tail}"
    ))
}

fn summary_request(model: &str, system: &str, user: String, max_tokens: usize) -> Request {
    Request {
        model: model.to_owned(),
        messages: vec![Message::system(system), Message::user(user)],
        temperature: Some(0.3),
        max_tokens: u32::try_from(max_tokens).ok(),
        ..Request::default()
    }
}

/// Node's `condenseForSummary` (non-checkpoint path): short input is
/// head-sliced, longer input map-reduced over at most eight chunks.
async fn condense<M: ChatModel>(serialized: &str, model: &M, model_id: &str) -> String {
    let len = js_len(serialized);
    if len <= 2 * SUMMARY_INPUT_CHARS {
        return js_slice(serialized, 0, SUMMARY_INPUT_CHARS).to_owned();
    }
    let chunks: Vec<&str> = (0..MAX_MAP_CHUNKS)
        .map(|k| k * SUMMARY_INPUT_CHARS)
        .take_while(|&start| start < len)
        .map(|start| js_slice(serialized, start, start + SUMMARY_INPUT_CHARS))
        .collect();
    if len > chunks.len() * SUMMARY_INPUT_CHARS {
        tracing::warn!(
            total_chars = len,
            "summarizer: history exceeds map-reduce cap — tail truncated"
        );
    }
    let mut partials = Vec::new();
    for (group_index, group) in chunks.chunks(4).enumerate() {
        let requests: Vec<Request> = group
            .iter()
            .map(|c| summary_request(model_id, MAP_SYSTEM, (*c).to_owned(), 250))
            .collect();
        let results = join_all(requests.iter().map(|r| model.complete(r))).await;
        for (k, result) in results.into_iter().enumerate() {
            match result {
                Ok(c) => partials.push(format!("[Part {}] {}", group_index * 4 + k + 1, c.content)),
                Err(e) => tracing::warn!(error = %e, "summarizer: a map-chunk summary failed"),
            }
        }
    }
    if partials.is_empty() {
        return js_slice(serialized, 0, SUMMARY_INPUT_CHARS).to_owned();
    }
    partials.join("\n\n")
}

/// Node's `createLLMSummary` without hooks or a continuation: a model summary
/// of `removed`, or the keyword fallback when the call fails.
pub async fn create_llm_summary<M: ChatModel>(
    removed: &[Message],
    model: &M,
    model_id: &str,
) -> Message {
    let ops = extract_file_operations(removed);
    let budget = summary_budget_tokens(removed);
    let condensed = condense(&serialize_conversation(removed), model, model_id).await;
    let prompt = build_summarization_prompt(
        &condensed,
        &ops,
        &SummarizationPromptOptions {
            budget_tokens: Some(budget),
            ..Default::default()
        },
    );
    match model
        .complete(&summary_request(
            model_id,
            SUMMARIZER_SYSTEM,
            prompt,
            budget,
        ))
        .await
    {
        Ok(c) => summary_message(&c.content, removed.len(), &ops),
        Err(e) => {
            tracing::warn!(error = %e, "Summary call failed; using the keyword summary");
            create_summary_message(removed)
        }
    }
}

/// Node's `mergeFileOperations`: `prev` then `next`, each path once, empty
/// paths dropped.
#[must_use]
pub fn merge_file_operations(prev: &FileOperations, next: &FileOperations) -> FileOperations {
    let dedupe = |a: &[String], b: &[String]| {
        let mut out: Vec<String> = Vec::new();
        for x in a.iter().chain(b) {
            if !x.is_empty() && !out.contains(x) {
                out.push(x.clone());
            }
        }
        out
    };
    FileOperations {
        read: dedupe(&prev.read, &next.read),
        written: dedupe(&prev.written, &next.written),
        edited: dedupe(&prev.edited, &next.edited),
    }
}

impl FileOperations {
    /// The stored `{ read, written, edited }` (`CompactionFileOps`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({ "read": self.read, "written": self.written, "edited": self.edited })
    }

    /// A stored `fileOps` bag; a missing or malformed list reads as empty.
    #[must_use]
    pub fn from_json(v: &Value) -> Self {
        let list = |k: &str| -> Vec<String> {
            v.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        Self {
            read: list("read"),
            written: list("written"),
            edited: list("edited"),
        }
    }
}

/// A durable checkpoint summary (`CreateLLMSummaryResult`).
#[derive(Debug, Clone, PartialEq)]
pub struct CheckpointSummary {
    /// `message.content`: the summary with its header and file-ops appendix.
    pub content: String,
    /// The raw summary text (what a `compaction_entries` row stores).
    pub summary_text: String,
    /// Cumulative file operations (previous merged with this pass's).
    pub file_ops: FileOperations,
}

/// What a checkpoint summary folds in.
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckpointOptions<'a> {
    pub previous_summary: Option<&'a str>,
    pub previous_file_ops: Option<&'a FileOperations>,
    pub user_instructions: Option<&'a str>,
}

/// `condenseForSummary` with `requireSuccess`: every chunk must summarise,
/// and the reduce runs again until it fits one pass.
async fn condense_checked<M: ChatModel>(
    serialized: &str,
    model: &M,
    model_id: &str,
) -> Result<String, String> {
    let len = js_len(serialized);
    if len <= SUMMARY_INPUT_CHARS {
        return Ok(serialized.to_owned());
    }
    if len > 128 * SUMMARY_INPUT_CHARS {
        return Err(
            "Checkpoint input exceeds safe summarization capacity; conversation retained".into(),
        );
    }
    let chunks: Vec<&str> = (0..len)
        .step_by(SUMMARY_INPUT_CHARS)
        .map(|start| js_slice(serialized, start, start + SUMMARY_INPUT_CHARS))
        .collect();
    let mut partials = Vec::new();
    for (group_index, group) in chunks.chunks(4).enumerate() {
        let requests: Vec<Request> = group
            .iter()
            .map(|c| summary_request(model_id, MAP_SYSTEM, (*c).to_owned(), 250))
            .collect();
        for (k, result) in join_all(requests.iter().map(|r| model.complete(r)))
            .await
            .into_iter()
            .enumerate()
        {
            match result {
                Ok(c) if !c.content.trim().is_empty() && c.finish_reason != "length" => {
                    partials.push(format!("[Part {}] {}", group_index * 4 + k + 1, c.content));
                }
                _ => {
                    return Err(
                        "Checkpoint summarization did not cover every chunk; conversation retained"
                            .into(),
                    );
                }
            }
        }
    }
    let reduced = partials.join("\n\n");
    if js_len(&reduced) > SUMMARY_INPUT_CHARS {
        if js_len(&reduced) >= len {
            return Err("Checkpoint reduction made no progress".into());
        }
        return Box::pin(condense_checked(&reduced, model, model_id)).await;
    }
    Ok(reduced)
}

/// Node's `createLLMSummary(removed, model, { requireSuccess: true, … })`:
/// the summary a session checkpoint publishes. Never the keyword fallback:
/// a failed, empty or truncated summary is an error.
///
/// # Errors
/// The model call failed, or its summary was empty or cut at `length`.
// ponytail: no `compact:before` hook (a hook-supplied summary) until the
// agent hooks are ported.
pub async fn create_checkpoint_summary<M: ChatModel>(
    removed: &[Message],
    model: &M,
    model_id: &str,
    opts: CheckpointOptions<'_>,
) -> Result<CheckpointSummary, String> {
    let current = extract_file_operations(removed);
    let file_ops = opts.previous_file_ops.map_or(current.clone(), |prev| {
        merge_file_operations(prev, &current)
    });
    let budget = summary_budget_tokens(removed);
    let condensed = condense_checked(&serialize_conversation(removed), model, model_id).await?;
    let prompt = build_summarization_prompt(
        &condensed,
        &file_ops,
        &SummarizationPromptOptions {
            budget_tokens: Some(budget),
            previous_summary: opts.previous_summary,
            user_instructions: opts.user_instructions,
        },
    );
    let result = model
        .complete(&summary_request(
            model_id,
            SUMMARIZER_SYSTEM,
            prompt,
            budget,
        ))
        .await
        .map_err(|e| e.message)?;
    if result.content.trim().is_empty() || result.finish_reason == "length" {
        return Err("Checkpoint summary was empty or truncated".into());
    }
    Ok(CheckpointSummary {
        content: summary_message(&result.content, removed.len(), &file_ops).content,
        summary_text: result.content,
        file_ops,
    })
}

/// Node's `compactMessagesWithSummary`: [`compact_messages`], then the
/// removed non-system messages are summarised into one system message placed
/// after the preserved system messages. Returns the history and how many
/// messages were removed.
// ponytail: no `compact:before` hook and no cache-reading continuation
// summary yet; both arrive with the hooks item (3) and the session-compaction port.
pub async fn compact_messages_with_summary<M: ChatModel>(
    messages: &[Message],
    opts: &CompactionOptions,
    model: &M,
    model_id: &str,
) -> (Vec<Message>, usize) {
    let Some(plan) = compaction_plan(messages, opts) else {
        return (messages.to_vec(), 0);
    };
    let removed_count = messages.len() - plan.len();
    let mut keep = vec![false; messages.len()];
    for &i in &plan {
        keep[i] = true;
    }
    let removed: Vec<Message> = messages
        .iter()
        .zip(&keep)
        .filter(|(m, k)| !**k && m.role != Role::System)
        .map(|(m, _)| m.clone())
        .collect();
    let compacted: Vec<Message> = plan.into_iter().map(|i| messages[i].clone()).collect();
    if removed.is_empty() {
        return (compacted, removed_count);
    }
    let summary = create_llm_summary(&removed, model, model_id).await;
    let (system, other): (Vec<Message>, Vec<Message>) =
        compacted.into_iter().partition(|m| m.role == Role::System);
    let mut out = system;
    out.push(summary);
    out.extend(other);
    (out, removed_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octipus_models::ToolCall;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "fs".into(),
            arguments: json!({ "path": "/a" }),
        }
    }

    #[test]
    fn serializes_roles_calls_and_tool_names() {
        let c = call("c1");
        let text = serialize_conversation(&[
            Message::user("hi"),
            Message::assistant("", vec![c.clone()]),
            Message::tool_result(&c, "Read file: /a"),
        ]);
        assert_eq!(
            text,
            "[USER]: hi\n\n[ASSISTANT]: \nTool calls: [{\"id\":\"c1\",\"name\":\"fs\",\"arguments\":{\"path\":\"/a\"}}]\n\n[TOOL (fs)]: Read file: /a"
        );
    }

    #[test]
    fn only_the_images_a_request_replays_count() {
        let text = vec![Message::user("hi"); 5];
        let mut images = text.clone();
        for m in &mut images {
            m.media.push(octipus_models::Media {
                kind: octipus_models::MediaKind::Image,
                pages: None,
                mime_type: "image/png".into(),
                path: Some("a.png".into()),
                data: None,
            });
        }
        assert_eq!(
            calculate_total_tokens(&images) - calculate_total_tokens(&text),
            REPLAY_RECENT_IMAGES * IMAGE_TOKENS
        );
    }

    #[test]
    fn extracts_file_operations_in_order_without_duplicates() {
        let c = call("c");
        let ops = extract_file_operations(&[
            Message::tool_result(&c, "Read file: /a\nWrote /b\nread FILE /a"),
            Message::tool_result(&c, "Edited: /c"),
            Message::user("Read file: /ignored"),
        ]);
        assert_eq!(ops.read, ["/a"]);
        assert_eq!(ops.written, ["/b"]);
        assert_eq!(ops.edited, ["/c"]);
    }

    #[test]
    fn soft_cap_cuts_back_to_half_and_is_idempotent() {
        let big = "x".repeat(3000);
        let c = call("c");
        let mut msgs: Vec<Message> = (0..11)
            .map(|_| Message::tool_result(&c, big.clone()))
            .collect();
        assert_eq!(truncate_oldest_tool_outputs(&mut msgs, 10), 6);
        assert!(msgs[5].content.ends_with(TOOL_OUTPUT_TRUNCATED_MARKER));
        assert_eq!(msgs[6].content.len(), 3000);
        assert_eq!(truncate_oldest_tool_outputs(&mut msgs, 10), 0);
    }

    fn raw(v: Value) -> Option<serde_json::Map<String, Value>> {
        match v {
            Value::Object(m) => Some(m),
            _ => None,
        }
    }

    fn with_raw(mut m: Message, v: Value) -> Message {
        m.provider_raw = raw(v);
        m
    }

    #[test]
    fn strips_only_claude_signed_reasoning() {
        let thinking = json!({ "type": "thinking", "thinking": "t", "signature": "s" });
        let text = json!({ "type": "text", "text": "x" });
        let mut msgs = vec![
            with_raw(
                Message::assistant("a", vec![]),
                json!({ "anthropicContent": [thinking, text] }),
            ),
            with_raw(
                Message::assistant("b", vec![]),
                json!({ "anthropicContent": [{ "type": "redacted_thinking", "data": "d" }] }),
            ),
            with_raw(
                Message::assistant("c", vec![]),
                json!({ "openrouterModel": "anthropic/claude-x", "reasoning_details": [1], "reasoning": "r" }),
            ),
            with_raw(
                Message::assistant("d", vec![]),
                json!({ "openrouterModel": "anthropic/claude-x", "reasoning": "r", "keep": 1 }),
            ),
            with_raw(
                Message::assistant("e", vec![]),
                json!({ "openrouterModel": "google/gemini", "reasoning_details": [1] }),
            ),
            with_raw(
                Message::assistant("f", vec![]),
                json!({ "thoughtSignature": "g" }),
            ),
        ];
        let mut deepseek = Message::assistant("g", vec![]);
        deepseek.reasoning_content = Some("ds".into());
        msgs.push(deepseek);
        strip_signed_reasoning(&mut msgs);
        assert_eq!(
            msgs[0].provider_raw,
            raw(json!({ "anthropicContent": [text] }))
        );
        assert_eq!(msgs[1].provider_raw, None);
        assert_eq!(msgs[2].provider_raw, None);
        assert_eq!(
            msgs[3].provider_raw,
            raw(json!({ "openrouterModel": "anthropic/claude-x", "keep": 1 }))
        );
        assert_eq!(
            msgs[4].provider_raw,
            raw(json!({ "openrouterModel": "google/gemini", "reasoning_details": [1] }))
        );
        assert_eq!(
            msgs[5].provider_raw,
            raw(json!({ "thoughtSignature": "g" }))
        );
        assert_eq!(msgs[6].reasoning_content.as_deref(), Some("ds"));
    }

    #[test]
    fn soft_cap_strips_signed_reasoning_from_the_first_cut_on() {
        let signed = json!({ "anthropicContent": [{ "type": "thinking", "thinking": "t", "signature": "s" }] });
        let c = call("c");
        let mut msgs = vec![with_raw(
            Message::assistant("", vec![c.clone()]),
            signed.clone(),
        )];
        msgs.push(Message::tool_result(&c, "small"));
        msgs.extend((0..11).flat_map(|_| {
            [
                with_raw(Message::assistant("", vec![c.clone()]), signed.clone()),
                Message::tool_result(&c, "x".repeat(3000)),
            ]
        }));
        assert_eq!(truncate_oldest_tool_outputs(&mut msgs, 10), 6);
        // Before the first cut output (index 3) the reasoning still matches.
        assert_eq!(msgs[0].provider_raw, raw(signed.clone()));
        assert_eq!(msgs[2].provider_raw, raw(signed));
        assert!(msgs[3..].iter().all(|m| m.provider_raw.is_none()));
    }

    #[test]
    fn compaction_keeps_blocks_and_a_user_anchor() {
        let c = call("c");
        let mut msgs = vec![Message::system("sys")];
        for i in 0..6 {
            msgs.push(Message::user(format!(
                "question {i} {}",
                "word ".repeat(40)
            )));
            msgs.push(Message::assistant("", vec![c.clone()]));
            msgs.push(Message::tool_result(&c, "result ".repeat(40)));
        }
        let opts = CompactionOptions {
            max_tokens: 200,
            preserve_recent_count: 2,
            ..Default::default()
        };
        let (out, removed) = compact_messages(&msgs, &opts);
        assert!(removed > 0);
        assert_eq!(out[0].role, Role::System);
        // The recent block is assistant + tool; its user turn rides along if it fits.
        let roles: Vec<Role> = out.iter().map(|m| m.role).collect();
        assert_eq!(roles.last(), Some(&Role::Tool));
        assert!(
            !roles
                .windows(2)
                .any(|w| w[0] == Role::System && w[1] == Role::Tool)
        );
    }

    #[test]
    fn keyword_summary_counts_and_topics() {
        let m = create_summary_message(&[
            Message::user("Deploy kubernetes cluster where"),
            Message::assistant("done", vec![]),
        ]);
        assert_eq!(
            m.content,
            "[Context Summary: 2 earlier messages were compacted. They included 1 user messages, 1 assistant responses, and 0 tool interactions. Key topics: deploy, kubernetes, cluster]"
        );
    }

    #[test]
    fn keyword_summary_keeps_the_first_ten_distinct_topics() {
        let words: Vec<String> = (0..20_000).map(|i| format!("topic{i:05}")).collect();
        let m = create_summary_message(&[
            Message::user("repeat repeat repeat"),
            Message::user(words.join(" ")),
        ]);
        let topics = m.content.split("Key topics: ").nth(1).unwrap();
        assert_eq!(topics, format!("repeat, {}]", words[..9].join(", ")));
    }

    #[test]
    fn summary_budget_is_bounded() {
        assert_eq!(
            summary_budget_tokens(&[Message::user("hi")]),
            SUMMARY_MIN_TOKENS
        );
    }
}
