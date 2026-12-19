//! Stage handoffs (`src/core/agent/handoff.ts`): the structured `handoff`
//! fence a stage emits, the prose fallbacks when it does not, the context
//! chain the next stage reads, and the stripping of pipeline control blocks
//! from what is stored and shown.
//!
//! Regexes are the Node literals, run by `regress` (ECMAScript semantics);
//! lengths and slices count UTF-16 units as JavaScript does.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Serialize;
use serde_json::Value;

use crate::text::{JsRegex, js_len, js_slice, js_string, js_tail, js_trim, js_trim_end, js_units};

/// `HANDOFF_EMIT_INSTRUCTION`: appended to every stage with an outgoing edge.
pub const HANDOFF_EMIT_INSTRUCTION: &str = "

---
PIPELINE HANDOFF — after your normal report above, append a fenced code block tagged `handoff` (open the fence with three backticks immediately followed by the word handoff) containing ONLY a JSON object with YOUR real values for these fields:
- completedWork (string): 1-3 sentence summary of what THIS stage produced
- decisions (string[]): key decisions the next stage must respect
- artifacts (string[]): file paths / URLs you created or changed
- openQuestions (string[]): anything unresolved the next stage should address
- nextStageInstructions (string): explicit, actionable instruction for the next stage
- confidence (\"high\" | \"medium\" | \"low\"): how confident you are in what you are handing off. An honest \"low\" is welcome — it routes a closer look at this stage rather than counting against you
- deferredUntil (optional ISO timestamp with timezone) and deferredReason: when this item cannot run before a date, report it here. The coordinator parks the stage until that date; no edits or retries are required.
- blockedOnDecision (optional object): {itemId, question, options?} naming the current item or an existing pending user-decision plan item. Use only for an unresolved user choice. Approval already given but still refused by enforcement is blockedOnPolicy, not another decision. The coordinator asks the user.
- blockedOnPolicy (optional string): the exact refused command and policy reason when enforcement prevents required work. If existing approval was not applied, report the binding that needs repair here. The coordinator parks the stage without another approval prompt or worker retry; a generic user decision does not grant tool permission.
- environmentBlocked (string, optional): the required gate command and exact missing toolchain/service error. Use only for a required contract gate or declared toolchain/service after checking the correct package cwd. A failed ad-hoc probe (missing tsx, package-local zod, wrong import path) is yours to fix. Never classify refused coordinator-only plan tools as environment failure.
- stopped (boolean): true only when you stopped before delivering this stage's work. The pipeline then re-runs this stage, so never report a stop as finished work

Use [] for any list with nothing to report. Emit the block exactly once — do not copy these field descriptions. It is internal pipeline data (stripped before the user sees it); keep your prose report above it.";

const HANDOFF_ITEM_MAX: usize = 500;

static HANDOFF_FENCE: LazyLock<JsRegex> =
    LazyLock::new(|| JsRegex::new("```handoff\\s*\\n?([\\s\\S]*?)\\n?```", ""));
static CONTRACT_FENCE: LazyLock<JsRegex> =
    LazyLock::new(|| JsRegex::new("```contract\\s*\\n[\\s\\S]*?\\n```", "gi"));
static JSON_FENCE: LazyLock<JsRegex> =
    LazyLock::new(|| JsRegex::new("```(?:json)?\\s*\\n([\\s\\S]*?)\\n```", "gi"));
static BLANK_RUNS: LazyLock<JsRegex> = LazyLock::new(|| JsRegex::new("\\n{3,}", "g"));
static OFFSET_SUFFIX: LazyLock<JsRegex> =
    LazyLock::new(|| JsRegex::new("(?:Z|[+-]\\d{2}:\\d{2})$", ""));
static FILE_PATH: LazyLock<JsRegex> = LazyLock::new(|| {
    JsRegex::new(
        "(?:^|\\s)((?:\\/[\\w.-]+)+(?:\\.\\w+)?|(?:\\.\\/|\\.\\.\\/)?(?:[\\w.-]+\\/)+[\\w.-]+(?:\\.\\w+)?)",
        "gm",
    )
});
static URL: LazyLock<JsRegex> = LazyLock::new(|| JsRegex::new("https?:\\/\\/[^\\s)>\\]]+", "g"));
static DECISION_MARKERS: LazyLock<JsRegex> = LazyLock::new(|| {
    JsRegex::new(
        "(?:^|\\n)\\s*[-*]\\s*(?:decided|chose|selected|opted|went with|using|will use|approach:|decision:)\\s*",
        "gi",
    )
});
static DECISION_PREFIX: LazyLock<JsRegex> = LazyLock::new(|| {
    JsRegex::new(
        "^(?:decided|chose|selected|opted|went with|using|will use|approach:|decision:)\\s*",
        "i",
    )
});
static QUESTION_MARKERS: LazyLock<JsRegex> = LazyLock::new(|| {
    JsRegex::new(
        "(?:^|\\n)\\s*[-*]\\s*(?:TODO|FIXME|question:|unclear:|need to|should we|open question:|concern:)\\s*",
        "gi",
    )
});
static QUESTION_PREFIX: LazyLock<JsRegex> = LazyLock::new(|| {
    JsRegex::new(
        "^(?:TODO|FIXME|question:|unclear:|need to|should we|open question:|concern:)\\s*",
        "i",
    )
});
static BULLET: LazyLock<JsRegex> = LazyLock::new(|| JsRegex::new("^[-*]\\s*", ""));
static TROUBLE: LazyLock<JsRegex> =
    LazyLock::new(|| JsRegex::new("\\b(?:error|warning|failed|failure)\\b", "i"));

/// One end of a handoff (`HandoffContext['from' | 'to']`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffEnd {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_index: Option<i64>,
}

/// `HandoffContext` as Node serialises it into `WalkState.handoffChain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffContext {
    pub id: String,
    /// `Date.toISOString()`.
    pub timestamp: String,
    pub from: HandoffEnd,
    pub to: HandoffEnd,
    pub original_request: String,
    pub completed_work: String,
    pub decisions: Vec<String>,
    pub open_questions: Vec<String>,
    pub artifacts: Vec<String>,
    pub instructions: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
}

/// `blockedOnDecision` of a structured handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffDecision {
    pub item_id: String,
    pub question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
}

/// `StructuredHandoff`: the fields of a `handoff` fence, coerced and bounded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredHandoff {
    pub decisions: Vec<String>,
    pub open_questions: Vec<String>,
    pub artifacts: Vec<String>,
    pub instructions: String,
    pub completed_work: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred_reason: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_on_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_on_decision: Option<HandoffDecision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_blocked: Option<String>,
    /// #43: plan items this stage waits on (`waitingOnItems`, or one
    /// `waitingOnItem`): recorded as dependencies, not as a time.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting_on_items: Vec<String>,
}

/// A stated `high|medium|low`, case- and whitespace-insensitive.
pub(crate) fn confidence_of(v: Option<&Value>) -> Option<String> {
    let c = js_trim(v?.as_str()?).to_lowercase();
    matches!(c.as_str(), "high" | "medium" | "low").then_some(c)
}

fn str_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| js_slice(s, 0, HANDOFF_ITEM_MAX).to_owned())
                .take(20)
                .collect()
        })
        .unwrap_or_default()
}

fn str_of(h: &Value, k: &str) -> String {
    h.get(k)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// `parseStructuredHandoff`: only an explicit `handoff` fence counts; a
/// malformed or absent one is `None` (the caller scrapes prose instead).
#[must_use]
pub fn parse_structured_handoff(output: &str) -> Option<StructuredHandoff> {
    let body = HANDOFF_FENCE.group(output, 1)?;
    let h: Value = serde_json::from_str(js_trim(body)).ok()?;
    if !(h.is_object() || h.is_array()) {
        return None;
    }
    let non_blank = |k: &str| {
        h.get(k)
            .and_then(Value::as_str)
            .filter(|s| !js_trim(s).is_empty())
    };
    let deferred_until = h
        .get("deferredUntil")
        .and_then(Value::as_str)
        .filter(|s| OFFSET_SUFFIX.test(s))
        // ponytail: RFC 3339 only; Date.parse also takes a few looser ISO shapes.
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| {
            d.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
    let decision = h
        .get("blockedOnDecision")
        .filter(|d| d.is_object() || d.is_array())
        .and_then(|d| {
            let item_id = d.get("itemId")?.as_str()?;
            let question = d.get("question")?.as_str()?;
            (js_len(js_trim(item_id)) >= 8 && !js_trim(question).is_empty()).then(|| {
                HandoffDecision {
                    item_id: item_id.to_owned(),
                    question: js_slice(question, 0, 4000).to_owned(),
                    options: d
                        .get("options")
                        .filter(|o| o.is_array())
                        .map(|o| str_array(Some(o)).into_iter().take(8).collect()),
                }
            })
        });
    let completed_work = str_of(&h, "completedWork");
    let instructions = Some(str_of(&h, "instructions"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| str_of(&h, "nextStageInstructions"));
    Some(StructuredHandoff {
        decisions: str_array(h.get("decisions")),
        open_questions: str_array(h.get("openQuestions")),
        artifacts: str_array(h.get("artifacts")),
        instructions,
        confidence: confidence_of(h.get("confidence")),
        deferred_reason: deferred_until.as_ref().map(|_| {
            [str_of(&h, "deferredReason"), completed_work.clone()]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or_else(|| "Item is not eligible yet.".to_owned())
        }),
        deferred_until,
        completed_work,
        stopped: h.get("stopped") == Some(&Value::Bool(true)),
        blocked_on_policy: non_blank("blockedOnPolicy").map(|s| js_slice(s, 0, 4000).to_owned()),
        blocked_on_decision: decision,
        environment_blocked: non_blank("environmentBlocked")
            .map(|s| js_slice(s, 0, 2000).to_owned()),
        waiting_on_items: match non_blank("waitingOnItem") {
            Some(one) => vec![js_trim(one).to_owned()],
            None => str_array(h.get("waitingOnItems")),
        },
    })
}

fn collapse_blank_runs(s: &str) -> String {
    BLANK_RUNS.replace_all(s, |_| "\n\n".to_owned())
}

/// `stripHandoffBlock`: the `handoff` fence removed from what is stored.
#[must_use]
pub fn strip_handoff_block(output: &str) -> String {
    static ALL: LazyLock<JsRegex> =
        LazyLock::new(|| JsRegex::new("```handoff\\s*\\n?[\\s\\S]*?\\n?```", "g"));
    js_trim_end(&collapse_blank_runs(
        &ALL.replace_all(output, |_| String::new()),
    ))
    .to_owned()
}

/// `stripPipelineControlBlocks`: handoff, contract and verdict blocks removed
/// for presentation; the gate keeps reading the raw reply.
#[must_use]
pub fn strip_pipeline_control_blocks(output: &str) -> String {
    let s = CONTRACT_FENCE.replace_all(&strip_handoff_block(output), |_| String::new());
    let s = JSON_FENCE.replace_all(&s, |m| {
        let block = &s[m.range()];
        let body = m.group(1).map_or("", |r| &s[r]);
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(body) else {
            return block.to_owned();
        };
        let verdict = ["passed", "verdict", "status", "result", "outcome"]
            .iter()
            .any(|k| record.contains_key(*k));
        let contract = record.contains_key("whatIDidNotCheck")
            || (record.contains_key("issues") && record.contains_key("feedback"));
        if verdict && contract {
            String::new()
        } else {
            block.to_owned()
        }
    });
    js_trim(&collapse_blank_runs(&s)).to_owned()
}

fn extract_decisions(output: &str) -> Vec<String> {
    output
        .split('\n')
        .map(js_trim)
        .filter(|t| DECISION_MARKERS.test(t))
        .map(|t| {
            let t = BULLET.replace_all(t, |_| String::new());
            js_trim(&DECISION_PREFIX.replace_all(&t, |_| String::new())).to_owned()
        })
        .filter(|c| (11..500).contains(&js_len(c)))
        .take(10)
        .collect()
}

fn extract_open_questions(output: &str) -> Vec<String> {
    let lines: Vec<&str> = output.split('\n').collect();
    let mut questions: Vec<String> = lines
        .iter()
        .map(|l| js_trim(l))
        .filter(|t| QUESTION_MARKERS.test(t))
        .map(|t| {
            let t = BULLET.replace_all(t, |_| String::new());
            js_trim(&QUESTION_PREFIX.replace_all(&t, |_| String::new())).to_owned()
        })
        .filter(|c| (6..500).contains(&js_len(c)))
        .collect();
    for line in &lines {
        let t = js_trim(line);
        if t.ends_with('?') && (16..300).contains(&js_len(t)) && !questions.iter().any(|q| q == t) {
            questions.push(t.to_owned());
        }
    }
    questions.truncate(8);
    questions
}

fn extract_artifacts(output: &str) -> Vec<String> {
    let mut artifacts: Vec<String> = Vec::new();
    let mut add = |a: &str| {
        if !artifacts.iter().any(|x| x == a) {
            artifacts.push(a.to_owned());
        }
    };
    for m in FILE_PATH.find_all(output) {
        if let Some(path) = m.group(1).map(|r| &output[r])
            && js_len(path) > 3
            && !path.starts_with("http")
            && !path.starts_with(|c: char| c.is_ascii_digit())
        {
            add(path);
        }
    }
    for m in URL.find_all(output) {
        add(&output[m.range()]);
    }
    artifacts.truncate(20);
    artifacts
}

/// `summarizeOutput`: short output whole; long output's head and tail.
fn summarize_output(output: &str) -> String {
    let trimmed = js_trim(output);
    if js_len(trimmed) <= 2000 {
        return trimmed.to_owned();
    }
    let first_part = js_slice(trimmed, 0, 800);
    let last_part = js_tail(trimmed, 800);
    let first_break = first_part.rfind("\n\n").map(|b| js_units(first_part, b));
    let last_break = last_part.find("\n\n").map(|b| js_units(last_part, b));
    let first = match first_break {
        Some(b) if b > 200 => js_slice(first_part, 0, b),
        _ => first_part,
    };
    let last = match last_break {
        Some(b) if b > 0 && b < 600 => js_slice(last_part, b, js_len(last_part)),
        _ => last_part,
    };
    format!("{first}\n\n[... output truncated ...]\n{last}")
}

/// `buildInstructions`: the role-transition hint and the trouble flag.
fn build_instructions(from: &HandoffEnd, to: &HandoffEnd, output: &str) -> String {
    let hint = match (from.role.as_str(), to.role.as_str()) {
        ("research", "coding") => Some(
            "Use the research findings above to guide implementation. Focus on the recommended approach.",
        ),
        ("research", "review") => {
            Some("Review the research methodology and verify the conclusions are well-supported.")
        }
        ("research", "design") => Some("Use the research findings to inform design decisions."),
        ("coding", "review") => Some(
            "Review the code changes for correctness, style, and potential issues. List specific file paths and line numbers for any concerns.",
        ),
        ("coding", "qa") => Some(
            "Test the implementation described above. Focus on edge cases and the specific requirements from the original request.",
        ),
        ("coding", "security") => Some(
            "Audit the code changes for security vulnerabilities, injection risks, and authentication issues.",
        ),
        ("review", "coding") => Some(
            "Address the review feedback listed above. Fix each issue mentioned and explain what was changed.",
        ),
        ("review", "qa") => Some(
            "The code has been reviewed. Proceed with testing, paying attention to any concerns raised in the review.",
        ),
        ("design", "coding") => Some(
            "Implement the design as specified. Follow the component structure and patterns outlined above.",
        ),
        _ => None,
    };
    let mut out: Vec<&str> = hint.into_iter().collect();
    if TROUBLE.test(output) {
        out.push("Note: The previous stage output contains errors or warnings — review them carefully before proceeding.");
    }
    out.join("\n")
}

/// `createHandoffContext`: the structured block's fields where it has them,
/// prose scraped from the stripped reply where it does not. `id` and
/// `timestamp` (ISO, milliseconds) are the caller's.
#[must_use]
pub fn create_handoff_context(
    from: HandoffEnd,
    to: HandoffEnd,
    original_request: &str,
    stage_output: &str,
    id: String,
    timestamp: String,
) -> HandoffContext {
    let structured = parse_structured_handoff(stage_output);
    let prose = strip_handoff_block(stage_output);
    let pick = |own: Option<&Vec<String>>, scrape: fn(&str) -> Vec<String>| {
        own.filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| scrape(&prose))
    };
    let s = structured.as_ref();
    let decisions = pick(s.map(|h| &h.decisions), extract_decisions);
    let open_questions = pick(s.map(|h| &h.open_questions), extract_open_questions);
    let artifacts = pick(s.map(|h| &h.artifacts), extract_artifacts);
    let completed_work = summarize_output(
        s.map(|h| h.completed_work.as_str())
            .filter(|w| !w.is_empty())
            .unwrap_or(&prose),
    );
    let built = build_instructions(&from, &to, &prose);
    let instructions = [s.map_or("", |h| h.instructions.as_str()), built.as_str()]
        .into_iter()
        .filter(|i| !i.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if structured.is_none() {
        tracing::info!(
            from = from
                .stage_name
                .as_deref()
                .filter(|n| !n.is_empty())
                .unwrap_or(&from.role),
            to = to
                .stage_name
                .as_deref()
                .filter(|n| !n.is_empty())
                .unwrap_or(&to.role),
            "handoff: no structured block found — fell back to prose extraction"
        );
    }
    HandoffContext {
        id,
        timestamp,
        confidence: s.and_then(|h| h.confidence.clone()),
        from,
        to,
        original_request: original_request.to_owned(),
        completed_work,
        decisions,
        open_questions,
        artifacts,
        instructions,
    }
}

impl HandoffContext {
    /// The JSON `WalkState.handoffChain` stores.
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

fn field<'a>(h: &'a Value, k: &str) -> &'a str {
    h.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn list(h: &Value, k: &str) -> Vec<String> {
    h.get(k)
        .and_then(Value::as_array)
        .map(|a| a.iter().map(js_string).collect())
        .unwrap_or_default()
}

/// `stageName || role` of one end of a stored handoff.
fn stage_label(end: Option<&Value>) -> String {
    let end = end.unwrap_or(&Value::Null);
    let name = field(end, "stageName");
    if name.is_empty() {
        field(end, "role")
    } else {
        name
    }
    .to_owned()
}

/// `formatHandoff`.
fn format_handoff(h: &Value) -> String {
    let mut s = vec![
        format!(
            "# Handoff: {} → {}",
            stage_label(h.get("from")),
            stage_label(h.get("to"))
        ),
        format!(
            "_Handoff ID: {} | {}_",
            field(h, "id"),
            field(h, "timestamp")
        ),
        format!("\n## Original Request\n{}", field(h, "originalRequest")),
        format!("\n## Completed Work\n{}", field(h, "completedWork")),
    ];
    let bullets = |l: Vec<String>| {
        l.iter()
            .map(|x| format!("- {x}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    for (key, title) in [
        ("decisions", "Key Decisions Made"),
        ("openQuestions", "Open Questions / Concerns"),
        ("artifacts", "Artifacts Produced"),
    ] {
        let l = list(h, key);
        if !l.is_empty() {
            s.push(format!("\n## {title}\n{}", bullets(l)));
        }
    }
    let instructions = field(h, "instructions");
    if !instructions.is_empty() {
        s.push(format!("\n## Instructions for Next Stage\n{instructions}"));
    }
    s.join("\n")
}

/// `formatHandoffChain`: one handoff as is, several as a cumulative history.
#[must_use]
pub fn format_handoff_chain(chain: &[Value]) -> String {
    match chain {
        [] => String::new(),
        [one] => format_handoff(one),
        [first, .., latest] => {
            let mut s = vec![
                "# Pipeline Handoff Context (cumulative)".to_owned(),
                format!("\n## Original Request\n{}", field(first, "originalRequest")),
                "\n## Stage History".to_owned(),
            ];
            for h in chain {
                let from = h.get("from").unwrap_or(&Value::Null);
                s.push(format!(
                    "\n### Stage: {} ({})",
                    stage_label(Some(from)),
                    field(from, "role")
                ));
                s.push(field(h, "completedWork").to_owned());
                let decisions = list(h, "decisions");
                if !decisions.is_empty() {
                    s.push(format!("**Decisions:** {}", decisions.join("; ")));
                }
                let artifacts = list(h, "artifacts");
                if !artifacts.is_empty() {
                    s.push(format!("**Artifacts:** {}", artifacts.join(", ")));
                }
            }
            let questions = list(latest, "openQuestions");
            if !questions.is_empty() {
                s.push(format!(
                    "\n## Current Open Questions\n{}",
                    questions
                        .iter()
                        .map(|q| format!("- {q}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ));
            }
            let instructions = field(latest, "instructions");
            if !instructions.is_empty() {
                s.push(format!("\n## Instructions for Next Stage\n{instructions}"));
            }
            s.join("\n")
        }
    }
}

/// `handoffConfidenceByStage`: each stage's stated confidence by stage index.
#[must_use]
pub fn handoff_confidence_by_stage(chain: &[Value]) -> HashMap<i64, String> {
    chain
        .iter()
        .filter_map(|h| {
            let i = h.get("from")?.get("stageIndex")?.as_i64()?;
            Some((i, confidence_of(h.get("confidence"))?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_compiles() {
        for re in [
            &HANDOFF_FENCE,
            &CONTRACT_FENCE,
            &JSON_FENCE,
            &BLANK_RUNS,
            &OFFSET_SUFFIX,
            &FILE_PATH,
            &URL,
            &DECISION_MARKERS,
            &DECISION_PREFIX,
            &QUESTION_MARKERS,
            &QUESTION_PREFIX,
            &BULLET,
            &TROUBLE,
        ] {
            assert!(re.compiled());
        }
    }
}
