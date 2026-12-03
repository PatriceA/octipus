//! Scorer gates (`src/core/swarm/scorers.ts`): deterministic checks a parent
//! attaches to `spawn_child` so a child's `ok` is verified, not trusted. A
//! failed gate turns the child `contract_failed`; the failures are what the
//! contract retry quotes back to the next attempt.
//!
//! The text and receipt checks run here. `file_exists` and
//! `command_exit_zero` need the child's workspace, permissions and shell
//! policy, which live above this crate: they go through a [`ScorerHost`].
//! Without one they refuse exactly as Node does for a child with no
//! workspace or no shell tool. `parseScorers` (the `spawn_child` argument
//! validator) and the host live in `octipus_tools::scorers`.

use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use octipus_models::js;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::receipt::SwarmReceipt;
use crate::text::{js_len, js_slice};

/// Characters of output or notes a text scorer looks at.
const MAX_SCAN_CHARS: usize = 100_000;
/// Tighter bound for `regex`: backtracking is super-linear.
const MAX_REGEX_SCAN_CHARS: usize = 10_000;
/// Upper bound on a scorer regex pattern (enforced by `parseScorers`).
pub const MAX_REGEX_PATTERN_LEN: usize = 200;
/// Ceiling on the whole gate, across every scorer of one spawn.
pub const MAX_SCORER_GATE: Duration = Duration::from_mins(15);
/// How much of a failing command's output is quoted back.
const MAX_COMMAND_OUTPUT_CHARS: usize = 2_000;

/// Delegation tools: they move work, they are not evidence of it.
const META_TOOLS: [&str; 3] = ["spawn_child", "collect_children", "escalate_to_other_lane"];

/// `ScorerTarget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScorerTarget {
    Output,
    Notes,
}

impl ScorerTarget {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Output => "output",
            Self::Notes => "notes",
        }
    }
}

/// `Scorer`, already validated (`parseScorers` runs at the tool boundary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Scorer {
    NonEmpty,
    Contains {
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<ScorerTarget>,
    },
    Regex {
        pattern: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flags: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<ScorerTarget>,
    },
    Json {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_keys: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        object: bool,
    },
    FileExists {
        path: String,
    },
    /// Judges the receipt, i.e. counters the executor observed.
    SideEffect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_files_changed: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_commands_run: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_tool_errors: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        require_working_tools: bool,
    },
    CommandExitZero {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Passes when any member passes; members run in order, first pass wins.
    AnyOf {
        scorers: Vec<Scorer>,
    },
}

impl Scorer {
    /// `scorer.kind`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::NonEmpty => "non_empty",
            Self::Contains { .. } => "contains",
            Self::Regex { .. } => "regex",
            Self::Json { .. } => "json",
            Self::FileExists { .. } => "file_exists",
            Self::SideEffect { .. } => "side_effect",
            Self::CommandExitZero { .. } => "command_exit_zero",
            Self::AnyOf { .. } => "any_of",
        }
    }
}

/// `ScorerFailure`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScorerFailure {
    pub scorer: String,
    pub reason: String,
    /// `Some(false)`: the child has no power over it, so no contract retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

impl ScorerFailure {
    fn new(scorer: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            scorer: scorer.into(),
            reason: reason.into(),
            retryable: None,
        }
    }

    fn fixed(scorer: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            retryable: Some(false),
            ..Self::new(scorer, reason)
        }
    }
}

/// `ScorerOutcome`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScorerOutcome {
    pub passed: bool,
    pub ran: u32,
    pub failures: Vec<ScorerFailure>,
    /// The gate could not judge (the run was cancelled); `passed` is then
    /// the absence of a verdict, not a favourable one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_evaluated: Option<String>,
}

/// `ScorerNotEvaluated`: the check was not judged (cancelled run).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NotEvaluated(pub String);

/// The checks that need the child's workspace and authority. Implemented by
/// the runtime that owns `WorkspaceFS`, permissions and the shell policy.
pub trait ScorerHost: Send + Sync {
    /// `file_exists` in the child's project or workspace.
    fn file_exists<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Option<ScorerFailure>>;

    /// `command_exit_zero` with the child's authority, finishing by `deadline`.
    ///
    /// # Errors
    ///
    /// [`NotEvaluated`] when the run was cancelled under the check.
    fn command<'a>(
        &'a self,
        command: &'a str,
        timeout_ms: Option<u64>,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Option<ScorerFailure>, NotEvaluated>>;

    /// Snapshot the child's tree before an attempt, once per child: every
    /// attempt calls it and only the first one measures (Node's
    /// `fsBaselines`), so a retry's diff still sees the earlier attempts'
    /// work. Called only when a scorer needs file evidence.
    fn baseline(&self) -> BoxFuture<'_, ()> {
        async {}.boxed()
    }

    /// Files that differ in the child's tree across its run (`null` = not
    /// measured), against [`Self::baseline`]. Asked only when a scorer needs
    /// file evidence.
    fn files_touched(&self) -> BoxFuture<'_, Option<u64>> {
        async { None }.boxed()
    }
}

/// `ScorableResult`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Scorable<'a> {
    pub output: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub receipt: Option<&'a SwarmReceipt>,
}

/// `ScorerContext`, the fields this crate reads.
#[derive(Clone, Copy, Default)]
pub struct ScorerContext<'a> {
    /// Workspace diff across the run (`filesTouched`).
    pub files_touched: Option<u64>,
    /// Overrides the default gate deadline.
    pub deadline: Option<Instant>,
    pub host: Option<&'a dyn ScorerHost>,
}

/// `renderContractFeedback`: the corrective brief of a contract retry, or
/// `None` when no defect can be named.
#[must_use]
pub fn render_contract_feedback(
    failures: &[ScorerFailure],
    attempt: u32,
    max_attempts: u32,
) -> Option<String> {
    if failures.is_empty() {
        return None;
    }
    let lines = failures
        .iter()
        .map(|f| format!("- {}: {}", f.scorer, f.reason))
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "PREVIOUS ATTEMPT REJECTED. This is attempt {} of {}.\n\
         Your last answer was produced but FAILED these deterministic checks:\n{lines}\n\n\
         Redo the task so every check above passes. The checks are mechanical and \
         will run again on this attempt — they inspect what you actually produced \
         (and, where they read the execution record, what you actually did), not \
         how you describe it. Fix the specific defect named; do not restate the \
         previous answer with different wording.",
        attempt + 1,
        max_attempts + 1
    ))
}

/// `formatCommandOutput`: a failing command's output for the failure reason,
/// keeping the end of each stream (stderr first), 2 000 characters in all.
#[must_use]
pub fn format_command_output(stdout: &str, stderr: &str) -> String {
    let err = js::trim(stderr);
    let out = js::trim(stdout);
    if err.is_empty() && out.is_empty() {
        return " with no output".to_owned();
    }
    let share = if !err.is_empty() && !out.is_empty() {
        MAX_COMMAND_OUTPUT_CHARS / 2
    } else {
        MAX_COMMAND_OUTPUT_CHARS
    };
    let (err_kept, err_omitted) = tail(err, if err.is_empty() { 0 } else { share });
    let out_budget = if out.is_empty() {
        0
    } else {
        MAX_COMMAND_OUTPUT_CHARS - js_len(err_kept)
    };
    let (out_kept, out_omitted) = tail(out, out_budget);
    let body = [err_kept, out_kept]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if body.is_empty() {
        return " with no output".to_owned();
    }
    let omitted = err_omitted + out_omitted;
    if omitted > 0 {
        format!(":\n…({omitted} earlier chars omitted)\n{body}")
    } else {
        format!(":\n{body}")
    }
}

/// The last `budget` UTF-16 units of `text` and how many were dropped.
fn tail(text: &str, budget: usize) -> (&str, usize) {
    let len = js_len(text);
    if budget == 0 {
        return ("", len);
    }
    if len <= budget {
        return (text, 0);
    }
    // ponytail: a cut inside a surrogate pair drops the whole pair (JS keeps
    // the lone half); reported counts stay JavaScript's.
    (js_slice(text, len - budget, len), len - budget)
}

/// `looksCatastrophic`: nested quantifiers prone to exponential backtracking.
#[must_use]
pub fn looks_catastrophic(pattern: &str) -> bool {
    JsRe::new(r"\([^)]*[+*}]\)\s*[+*{]", "").is_ok_and(|re| re.test(pattern))
}

/// `deriveSchemaScorer`: object-ness plus the schema's `required` keys.
#[must_use]
pub fn derive_schema_scorer(schema: &Value) -> Option<Scorer> {
    let s = schema.as_object()?;
    let required_keys = s
        .get("required")
        .and_then(Value::as_array)
        .map(|r| {
            r.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(Scorer::Json {
        required_keys: Some(required_keys),
        object: true,
    })
}

/// `deriveCodeDiffScorer`: a declared `code-diff` must change a file.
#[must_use]
pub fn derive_code_diff_scorer(shape: Option<&str>) -> Option<Scorer> {
    (shape == Some("code-diff")).then_some(Scorer::SideEffect {
        min_files_changed: Some(1),
        min_commands_run: None,
        max_tool_errors: None,
        require_working_tools: false,
    })
}

/// `deriveToolOutageScorer`: on every spawn.
#[must_use]
pub const fn derive_tool_outage_scorer() -> Scorer {
    Scorer::SideEffect {
        min_files_changed: None,
        min_commands_run: None,
        max_tool_errors: None,
        require_working_tools: true,
    }
}

/// The gates a spawned child runs under, in Node's order: the schema gate
/// (only for a `json` deliverable), the `code-diff` gate, the tool-outage
/// gate, then the parent's own scorers.
#[must_use]
pub fn effective_scorers(
    shape: Option<&str>,
    schema: Option<&Value>,
    explicit: &[Scorer],
) -> Vec<Scorer> {
    let schema = (shape == Some("json"))
        .then(|| schema.and_then(derive_schema_scorer))
        .flatten();
    schema
        .into_iter()
        .chain(derive_code_diff_scorer(shape))
        .chain([derive_tool_outage_scorer()])
        .chain(explicit.iter().cloned())
        .collect()
}

/// Whether a gate over these scorers needs the workspace diff.
#[must_use]
pub fn wants_file_evidence(shape: Option<&str>, scorers: &[Scorer]) -> bool {
    shape == Some("code-diff")
        || scorers.iter().any(|s| {
            matches!(
                s,
                Scorer::SideEffect {
                    min_files_changed: Some(_),
                    ..
                }
            )
        })
}

/// `applyScorerVerdict`: whether the contract failed, and the notes with the
/// interruption and failures appended.
#[must_use]
pub fn apply_scorer_verdict(
    outcome: &ScorerOutcome,
    notes: Option<&str>,
) -> (bool, Option<String>) {
    let mut notes = notes.map(str::to_owned);
    let mut append = |line: String| {
        notes = Some(match notes.take() {
            Some(n) if !n.is_empty() => format!("{n}\n{line}"),
            _ => line,
        });
    };
    if let Some(reason) = &outcome.not_evaluated {
        append(format!("Scorer gate not evaluated: {reason}"));
    }
    let failed = !outcome.passed;
    if failed {
        append(format!(
            "Scorer gate failed: {}",
            outcome
                .failures
                .iter()
                .map(|f| format!("{}: {}", f.scorer, f.reason))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    (failed, notes)
}

/// `runScorers`: every scorer in order under one gate deadline; `passed`
/// only when all pass. A check that could not be judged ends the gate with
/// `notEvaluated`, keeping the verdicts already reached.
pub async fn run_scorers(
    scorers: &[Scorer],
    result: Scorable<'_>,
    ctx: ScorerContext<'_>,
) -> ScorerOutcome {
    let deadline = ctx
        .deadline
        .unwrap_or_else(|| Instant::now() + MAX_SCORER_GATE);
    let ctx = ScorerContext {
        deadline: Some(deadline),
        ..ctx
    };
    let mut failures = Vec::new();
    let mut ran = 0;
    for scorer in scorers {
        if Instant::now() >= deadline {
            failures.push(ScorerFailure::new(
                scorer.kind(),
                format!(
                    "the verification gate exceeded its overall {}ms budget before this check ran",
                    MAX_SCORER_GATE.as_millis()
                ),
            ));
            break;
        }
        ran += 1;
        match evaluate(scorer, result, ctx, deadline).await {
            Ok(None) => {}
            Ok(Some(f)) => failures.push(f),
            Err(NotEvaluated(reason)) => {
                tracing::info!(scorer = scorer.kind(), %reason, "Scorer gate not evaluated");
                return ScorerOutcome {
                    passed: failures.is_empty(),
                    ran: ran - 1,
                    failures,
                    not_evaluated: Some(reason),
                };
            }
        }
    }
    ScorerOutcome {
        passed: failures.is_empty(),
        ran,
        failures,
        not_evaluated: None,
    }
}

/// `truncate(s, max)`: at most `max` UTF-16 units, the last one `…`.
#[must_use]
pub fn truncate(s: &str, max: usize) -> String {
    if js_len(s) > max {
        format!("{}…", js_slice(s, 0, max - 1))
    } else {
        s.to_owned()
    }
}

/// `asText`: the targeted field, empty when absent, bounded.
fn as_text(result: Scorable<'_>, on: ScorerTarget) -> &str {
    let v = match on {
        ScorerTarget::Output => result.output,
        ScorerTarget::Notes => result.notes,
    };
    js_slice(v.unwrap_or_default(), 0, MAX_SCAN_CHARS)
}

/// `stripJsonFence`.
fn strip_json_fence(s: &str) -> &str {
    let inner = JsRe::new(r"```(?:json)?\s*\n?([\s\S]*?)\n?```", "")
        .ok()
        .and_then(|re| re.group1(s))
        .unwrap_or(s);
    js::trim(inner)
}

fn evaluate<'a>(
    scorer: &'a Scorer,
    result: Scorable<'a>,
    ctx: ScorerContext<'a>,
    deadline: Instant,
) -> BoxFuture<'a, Result<Option<ScorerFailure>, NotEvaluated>> {
    async move {
        Ok(match scorer {
            Scorer::AnyOf { scorers } => {
                let mut misses = Vec::new();
                for member in scorers {
                    match evaluate(member, result, ctx, deadline).await? {
                        None => return Ok(None),
                        Some(f) => misses.push(f),
                    }
                }
                Some(ScorerFailure {
                    scorer: format!(
                        "any_of({})",
                        scorers
                            .iter()
                            .map(Scorer::kind)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    reason: format!(
                        "none of the {} alternatives passed — {}",
                        misses.len(),
                        misses
                            .iter()
                            .map(|m| format!("{}: {}", m.scorer, m.reason))
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                    retryable: Some(misses.iter().any(|m| m.retryable != Some(false))),
                })
            }
            Scorer::NonEmpty => js::trim(as_text(result, ScorerTarget::Output))
                .is_empty()
                .then(|| ScorerFailure::new("non_empty", "output is empty")),
            Scorer::Contains { value, on } => {
                let on = on.unwrap_or(ScorerTarget::Output);
                (!as_text(result, on).contains(value.as_str())).then(|| {
                    ScorerFailure::new(
                        format!("contains({})", on.as_str()),
                        format!(
                            "{} does not contain \"{}\"",
                            on.as_str(),
                            truncate(value, 60)
                        ),
                    )
                })
            }
            Scorer::Regex { pattern, flags, on } => regex_failure(
                pattern,
                flags.as_deref(),
                on.unwrap_or(ScorerTarget::Output),
                result,
            ),
            Scorer::Json {
                required_keys,
                object,
            } => json_failure(result.output, required_keys.as_deref(), *object),
            Scorer::FileExists { path } => match ctx.host {
                Some(host) => host.file_exists(path).await,
                None => Some(ScorerFailure::fixed(
                    "file_exists",
                    "the child has no workspace to look in",
                )),
            },
            Scorer::SideEffect {
                min_files_changed,
                min_commands_run,
                max_tool_errors,
                require_working_tools,
            } => side_effect_failure(
                result.receipt,
                ctx.files_touched,
                (*min_files_changed, *min_commands_run, *max_tool_errors),
                *require_working_tools,
            ),
            Scorer::CommandExitZero {
                command,
                timeout_ms,
            } => match ctx.host {
                Some(host) => host.command(command, *timeout_ms, deadline).await?,
                None => Some(ScorerFailure::fixed(
                    format!("command_exit_zero({})", truncate(command, 40)),
                    "this child does not hold the shell tool, so the command was not run — \
                     attach this scorer only to a role that runs commands",
                )),
            },
        })
    }
    .boxed()
}

fn regex_failure(
    pattern: &str,
    flags: Option<&str>,
    on: ScorerTarget,
    result: Scorable<'_>,
) -> Option<ScorerFailure> {
    let label = format!("regex({})", truncate(pattern, 60));
    let flags = flags.unwrap_or_default();
    match JsRe::new(pattern, flags) {
        Err(e) => Some(ScorerFailure::new(label, format!("invalid regex: {e}"))),
        Ok(re) => {
            // Tighter bound than the other text scorers: backtracking.
            let text = js_slice(as_text(result, on), 0, MAX_REGEX_SCAN_CHARS);
            (!re.test(text)).then(|| {
                ScorerFailure::new(
                    label,
                    format!(
                        "{} does not match /{}/{flags}",
                        on.as_str(),
                        truncate(pattern, 60)
                    ),
                )
            })
        }
    }
}

/// `JSON.parse` acceptance without recursion or a tree: Node has no nesting
/// limit where `serde_json` stops at 128, and a recursive parse (or drop) of
/// model output is a stack overflow waiting for deep enough input. `None`
/// is invalid JSON; `Some(None)` valid but not an object; otherwise the
/// top-level object's keys (lone-surrogate keys, which no Rust string can
/// equal, are left out).
#[expect(
    clippy::option_option,
    reason = "invalid / not an object / keys are three distinct answers"
)]
fn json_shape(text: &str) -> Option<Option<Vec<String>>> {
    let b = text.as_bytes();
    let mut i = skip_ws(b, 0);
    let mut keys = (b.get(i) == Some(&b'{')).then(Vec::new);
    let mut stack: Vec<u8> = Vec::new();
    'value: loop {
        i = skip_ws(b, i);
        match *b.get(i)? {
            open @ (b'{' | b'[') => {
                let close = if open == b'{' { b'}' } else { b']' };
                i = skip_ws(b, i + 1);
                if b.get(i) == Some(&close) {
                    i += 1;
                } else {
                    stack.push(open);
                    if open == b'{' {
                        i = json_key(text, i, stack.len() == 1, keys.as_mut())?;
                    }
                    continue 'value;
                }
            }
            b'"' => i = json_string_end(b, i)?,
            b't' | b'n'
                if b.get(i..i + 4)
                    .is_some_and(|w| w == b"true" || w == b"null") =>
            {
                i += 4;
            }
            b'f' if b.get(i..i + 5) == Some(b"false") => i += 5,
            _ => i = json_number_end(b, i)?,
        }
        // After a value: close containers until a comma asks for the next one.
        loop {
            i = skip_ws(b, i);
            let Some(&top) = stack.last() else {
                return (i == b.len()).then_some(keys);
            };
            match *b.get(i)? {
                b',' => {
                    i += 1;
                    if top == b'{' {
                        i = json_key(text, i, stack.len() == 1, keys.as_mut())?;
                    }
                    continue 'value;
                }
                c if c == top + 2 => {
                    // `{`+2 is `}`, `[`+2 is `]`.
                    i += 1;
                    stack.pop();
                }
                _ => return None,
            }
        }
    }
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while matches!(b.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

/// `"key" :` at `i`; returns the index after the colon.
fn json_key(text: &str, i: usize, top: bool, keys: Option<&mut Vec<String>>) -> Option<usize> {
    let b = text.as_bytes();
    let start = skip_ws(b, i);
    (b.get(start) == Some(&b'"')).then_some(())?;
    let end = json_string_end(b, start)?;
    if top
        && let Some(keys) = keys
        && let Ok(key) = serde_json::from_str::<String>(&text[start..end])
    {
        keys.push(key);
    }
    let colon = skip_ws(b, end);
    (b.get(colon) == Some(&b':')).then_some(colon + 1)
}

fn json_string_end(b: &[u8], mut i: usize) -> Option<usize> {
    i += 1;
    loop {
        match *b.get(i)? {
            b'"' => return Some(i + 1),
            b'\\' => match *b.get(i + 1)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 2,
                b'u' if b.get(i + 2..i + 6)?.iter().all(u8::is_ascii_hexdigit) => i += 6,
                _ => return None,
            },
            c if c < 0x20 => return None,
            _ => i += 1,
        }
    }
}

fn json_number_end(b: &[u8], mut i: usize) -> Option<usize> {
    let digits = |mut i: usize| {
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        (i > start).then_some(i)
    };
    if b.get(i) == Some(&b'-') {
        i += 1;
    }
    i = if b.get(i) == Some(&b'0') {
        i + 1
    } else {
        digits(i)?
    };
    if b.get(i) == Some(&b'.') {
        i = digits(i + 1)?;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        i = digits(i)?;
    }
    Some(i)
}

fn json_failure(
    output: Option<&str>,
    required_keys: Option<&[String]>,
    object: bool,
) -> Option<ScorerFailure> {
    let fail = |reason: &str| Some(ScorerFailure::new("json", reason));
    // A non-string output (absent) is judged as is: not an object.
    let keys = match output {
        Some(raw) => match json_shape(strip_json_fence(raw)) {
            Some(keys) => keys,
            None => return fail("output is not valid JSON"),
        },
        None => None,
    };
    if object && keys.is_none() {
        return fail("output is not a JSON object");
    }
    let required = required_keys.unwrap_or_default();
    if !required.is_empty() {
        let Some(keys) = keys else {
            return fail("output is not a JSON object, so required keys cannot be present");
        };
        let missing: Vec<&str> = required
            .iter()
            .filter(|k| !keys.contains(k))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Some(ScorerFailure::new(
                "json",
                format!("missing required keys: {}", missing.join(", ")),
            ));
        }
    }
    None
}

fn side_effect_failure(
    receipt: Option<&SwarmReceipt>,
    files_touched: Option<u64>,
    (min_files, min_commands, max_errors): (Option<u64>, Option<u64>, Option<u64>),
    require_working_tools: bool,
) -> Option<ScorerFailure> {
    // Nothing observable (no receipt, or a worker without counters): the gate
    // cannot tell "did nothing" from "could not see", so it passes.
    let receipt = receipt.filter(|r| r.unavailable.is_empty())?;
    let s = &receipt.side_effects;
    let mut misses = Vec::new();
    if let Some(min) = min_files
        && s.files_changed < min
        && files_touched.is_none_or(|n| n < min)
    {
        misses.push(format!(
            "filesChanged={} (expected >= {min}){}",
            s.files_changed,
            files_touched
                .map(|n| format!(", and only {n} file(s) differ in the workspace"))
                .unwrap_or_default()
        ));
    }
    if let Some(min) = min_commands
        && s.commands_run < min
    {
        misses.push(format!(
            "commandsRun={} (expected >= {min})",
            s.commands_run
        ));
    }
    if let Some(max) = max_errors
        && s.tool_errors > max
    {
        misses.push(format!("toolErrors={} (expected <= {max})", s.tool_errors));
    }
    if require_working_tools {
        let substantive: u64 = s
            .by_name
            .iter()
            .filter(|(name, _)| !META_TOOLS.contains(&name.as_str()))
            .map(|(_, n)| n)
            .sum();
        if s.tool_errors > 0 && substantive == 0 {
            misses.push(format!(
                "every tool call failed ({} error(s), 0 succeeded) — the deliverable cannot be based on anything the tools returned",
                s.tool_errors
            ));
        }
    }
    (!misses.is_empty()).then(|| {
        ScorerFailure::new(
            "side_effect",
            format!(
                "the child's own execution record contradicts a completed deliverable: {}",
                misses.join("; ")
            ),
        )
    })
}

/// A JavaScript `RegExp` for `test` and the first capture: ECMAScript syntax
/// over UTF-16 code units (Unicode code points with `u`/`v`), `y` anchored at
/// index 0; `d` and `g` do not change a fresh `test`.
struct JsRe {
    re: regress::Regex,
    unicode: bool,
    sticky: bool,
}

impl JsRe {
    fn new(pattern: &str, flags: &str) -> Result<Self, String> {
        let invalid = || format!("Invalid flags supplied to RegExp constructor '{flags}'");
        let mut seen = String::new();
        for c in flags.chars() {
            if !"dgimsuvy".contains(c) || seen.contains(c) {
                return Err(invalid());
            }
            seen.push(c);
        }
        if seen.contains('u') && seen.contains('v') {
            return Err(invalid());
        }
        let unicode = seen.contains('u') || seen.contains('v');
        let f = regress::Flags {
            icase: seen.contains('i'),
            multiline: seen.contains('m'),
            dot_all: seen.contains('s'),
            unicode: seen.contains('u'),
            unicode_sets: seen.contains('v'),
            ..regress::Flags::default()
        };
        let compiled = if unicode {
            regress::Regex::with_flags(pattern, f)
        } else {
            regress::Regex::from_unicode(pattern.encode_utf16().map(u32::from), f)
        };
        compiled
            .map(|re| Self {
                re,
                unicode,
                sticky: seen.contains('y'),
            })
            // Deviation: the reason after the pattern is regress's wording, not V8's.
            .map_err(|e| format!("Invalid regular expression: /{pattern}/{flags}: {e}"))
    }

    fn first(&self, units: &[u16]) -> Option<regress::Match> {
        let m = if self.unicode {
            self.re.find_from_utf16(units, 0).next()
        } else {
            self.re.find_from_ucs2(units, 0).next()
        }?;
        (!self.sticky || m.start() == 0).then_some(m)
    }

    fn test(&self, text: &str) -> bool {
        let units: Vec<u16> = text.encode_utf16().collect();
        self.first(&units).is_some()
    }

    /// `text.match(re)?.[1]`, on a char boundary.
    fn group1<'t>(&self, text: &'t str) -> Option<&'t str> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let range = self.first(&units)?.group(1)?;
        Some(js_slice(text, range.start, range.end))
    }
}
