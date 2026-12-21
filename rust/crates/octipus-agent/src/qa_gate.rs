//! The QA verdict gate of a pipeline auditor stage, ported from
//! `src/core/agent/pipeline-manager.ts` (`parseQAResult`, `aliasVerdict`,
//! `parseProseVerdict`, `gateQaVerdict`, the verdict-contract prompts),
//! `audit-coverage.ts`, `qa-decision.ts` and `attempt-ledger.ts`.
//!
//! Pure: the gate returns the verdict plus the `verification_evidence` rows
//! Node records, and the caller writes them. The decision model is the
//! caller's closure (`applyDecisionQaVerdict`'s `decide`). Regexes are Node's
//! literals run by `regress`; lengths count UTF-16 units.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::handoff::{HANDOFF_EMIT_INSTRUCTION, confidence_of, strip_pipeline_control_blocks};
use crate::pipeline_walk::Verdict;
use crate::text::{JsRegex, js_slice, js_string, js_tail, js_trim};

/// Prefix of the issue the gate adds for each criterion a pass reported unmet.
pub const UNMET_CRITERION_PREFIX: &str = "Acceptance criterion not met: ";

/// `QA_VERDICT_JSON_INSTRUCTION`: the verdict contract, after the work.
pub const QA_VERDICT_JSON_INSTRUCTION: &str = "

---
QA VERDICT (required) — append your verdict now, as a fenced code block tagged `json` (three backticks then the word json) containing ONLY an object of this shape, with YOUR values in place of the placeholders:

    {
      \"passed\": <true|false>,
      \"confidence\": <\"high\"|\"medium\"|\"low\">,
      \"issues\": [<one short string per blocking issue; [] when none>],
      \"feedback\": <one paragraph that NAMES each stage you audited and what you checked about it>,
      \"whatIDidNotCheck\": [<one short string per thing you did not verify; never empty on a pass — \"nothing, the change is trivial\" is a valid entry>]
    }

`passed` is false if ANY critical or major issue remains. An honest `\"low\"` confidence is welcome — it routes follow-up work rather than counting against you. A pass whose `feedback` does not account for the stages it covers is rejected and re-run.

Long gates (whole test suites, race tests, compose builds) need shell__run timeout of at least 1800000 ms; run them one after another, not in parallel; in a stage shorter limits are raised to that floor. A command killed by its own timeout is not an environment block. It may leave partial effects: inspect them before retrying with a larger timeout. Further commands require recovery review unless the user-approved run profile explicitly enables allowTimedOutCommands and covers that exact call. Size limits generously instead of retrying short ones. If a required gate cannot run because a toolchain, test database or Docker socket is unavailable, include the exact command and error in issues and say ENVIRONMENT BLOCKED. Do not classify an unavailable environment as a code defect or invent a pass. The pipeline pauses for repair.

Emit the block exactly once, as the LAST thing in your reply (after the handoff block, when one is asked for). A pass/fail status line in your prose report does NOT replace the block.";

/// `QA_VERDICT_JSON_LEAD`: the same contract, stated before the work.
pub const QA_VERDICT_JSON_LEAD: &str = "OUTPUT CONTRACT — read this first.

Your reply MUST END with a fenced `json` verdict block. A report without one is not accepted: you will be asked again for the block alone, and if it still does not come the pipeline stops at this stage, so writing a thorough report and forgetting the block can fail the whole run. The field list is repeated at the end of this message.

---

";

const UNPARSEABLE_REASON: &str = "the stage produced no machine-readable verdict. Emit the required ```json block with passed / confidence / issues / feedback / whatIDidNotCheck — a verdict nobody can read cannot be audited, and an unaudited pass is not a pass.";

const DECISION_REJECTION: &str =
    "The decision model found blocking issues in the audit report despite its passing verdict.";

/// One `criteria` entry of a verdict (`CriterionVerdict`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriterionVerdict {
    pub criterion: String,
    pub met: bool,
    pub evidence: String,
}

/// `QAValidationResult`, as the gate builds it. Serialises to Node's JSON.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaResult {
    pub passed: bool,
    pub issues: Vec<String>,
    pub feedback: String,
    /// A JSON number, as the model wrote it.
    pub retry_count: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    #[serde(rename = "whatIDidNotCheck", skip_serializing_if = "Option::is_none")]
    pub what_i_did_not_check: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Vec<CriterionVerdict>>,
    /// `json`, `inline` or `prose`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_gate_failed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_gate_reason: Option<&'static str>,
}

impl QaResult {
    fn new(passed: bool, issues: Vec<String>, feedback: String, source: &'static str) -> Self {
        Self {
            passed,
            issues,
            feedback,
            retry_count: json!(0),
            confidence: None,
            what_i_did_not_check: None,
            criteria: None,
            source: Some(source),
            audit_gate_failed: None,
            audit_gate_reason: None,
        }
    }

    fn is_json(&self) -> bool {
        self.source == Some("json")
    }
}

impl From<&QaResult> for Verdict {
    fn from(q: &QaResult) -> Self {
        serde_json::to_value(q)
            .and_then(serde_json::from_value)
            .unwrap_or_default()
    }
}

// ── Parsing ─────────────────────────────────────────────────────────────

fn re(pattern: &str, flags: &str) -> JsRegex {
    JsRegex::new(pattern, flags)
}

static FENCE: LazyLock<JsRegex> = LazyLock::new(|| {
    re(
        "```[ \\t]*([A-Za-z0-9_+-]*)[ \\t]*\\n?([\\s\\S]*?)\\n?[ \\t]*```",
        "g",
    )
});
static VERDICT_FENCE_TAG: LazyLock<JsRegex> =
    LazyLock::new(|| re("^(?:json[c5]?|javascript|js)?$", "i"));
static PASS_WORDS: LazyLock<JsRegex> = LazyLock::new(|| {
    re(
        "^(pass(ed)?|approve[ds]?|ok|accept(ed)?|green|success(ful)?)$",
        "i",
    )
});
static FAIL_WORDS: LazyLock<JsRegex> = LazyLock::new(|| {
    re(
        "^(fail(ed)?|reject(ed)?|block(ed)?|deny|denied|needs[-_\\s]?work|red)$",
        "i",
    )
});
static CONFIDENCE: LazyLock<JsRegex> =
    LazyLock::new(|| re("confidence[\"\\s]*[:=]\\s*[\"']?(high|medium|low)", "i"));
static INLINE_PASSED: LazyLock<JsRegex> =
    LazyLock::new(|| re("\"passed\"\\s*:\\s*(true|false)", ""));
static INLINE_ISSUES: LazyLock<JsRegex> =
    LazyLock::new(|| re("\"issues\"\\s*:\\s*\\[([\\s\\S]*?)\\]", ""));
static INLINE_FEEDBACK: LazyLock<JsRegex> =
    LazyLock::new(|| re("\"feedback\"\\s*:\\s*\"([\\s\\S]*?)\"", ""));
static EDGE_QUOTES: LazyLock<JsRegex> = LazyLock::new(|| re("^\"|\"$", "g"));
static NEGATIVE: LazyLock<Vec<JsRegex>> = LazyLock::new(|| {
    vec![
        re("Overall\\s+status\\s*:\\s*FAIL\\b", "i"),
        re("Overall\\s+status\\s*:\\s*PASS\\s+WITH\\s+NOTES\\b", "i"),
        re(
            "Rate\\s+overall\\s+quality\\s*:\\s*(?:Needs\\s+Work|Critical\\s+Issues)\\b",
            "i",
        ),
        re(
            "Overall\\s+quality\\s*:\\s*(?:Needs\\s+Work|Critical\\s+Issues)\\b",
            "i",
        ),
        re("\\bVerdict\\s*:\\s*(?:fail|reject|not\\s+ready)\\b", "i"),
        re("^[#*\\s]*FAIL\\b", "im"),
    ]
});
static POSITIVE: LazyLock<Vec<JsRegex>> = LazyLock::new(|| {
    vec![
        re(
            "Overall\\s+status\\s*:\\s*PASS\\b(?!\\s+WITH\\s+NOTES)",
            "i",
        ),
        re(
            "Rate\\s+overall\\s+quality\\s*:\\s*(?:Excellent|Good)\\b",
            "i",
        ),
        re("Overall\\s+quality\\s*:\\s*(?:Excellent|Good)\\b", "i"),
        re("\\bVerdict\\s*:\\s*(?:pass|approve|ready)\\b", "i"),
        re("^[#*\\s]*PASS\\b", "im"),
    ]
});
static ISSUES_SECTION: LazyLock<JsRegex> = LazyLock::new(|| {
    re(
        "(?:^|\\n)\\s*(?:#{1,4}\\s+|\\*\\*)\\s*(?:Issues\\s+found|Issues|Critical\\s+Issues|Problems|Findings)\\b[^\\n]*\\n([\\s\\S]*?)(?=\\n\\s*(?:#{1,4}\\s+|\\*\\*[A-Z])|\\n\\s*$|$)",
        "i",
    )
});
static ISSUE_BULLET: LazyLock<JsRegex> = LazyLock::new(|| re("^\\s*[-*•]\\s*", ""));
static NUMBERED: LazyLock<JsRegex> = LazyLock::new(|| re("^(?:criterion |c |ac )?(\\d{1,2})$", ""));
static HASH_NUMBERED: LazyLock<JsRegex> = LazyLock::new(|| re("^#(\\d{1,2})$", ""));

const VERDICT_KEYS: [&str; 5] = ["passed", "verdict", "status", "result", "outcome"];
const ISSUE_KEYS: [&str; 5] = [
    "issues",
    "blockers",
    "problems",
    "critical_issues",
    "criticalIssues",
];
const FEEDBACK_KEYS: [&str; 5] = ["feedback", "summary", "notes", "rationale", "reasoning"];
const NOT_CHECKED_KEYS: [&str; 4] = [
    "whatIDidNotCheck",
    "what_i_did_not_check",
    "notChecked",
    "not_checked",
];
const AUDIT_VOCAB_KEYS: [&str; 11] = [
    "verdict",
    "blockers",
    "critical_issues",
    "criticalIssues",
    "recommendations",
    "confidence",
    "certainty",
    "whatIDidNotCheck",
    "what_i_did_not_check",
    "notChecked",
    "not_checked",
];

/// `normalizeStringList`: a bare string counts as a one-entry list.
fn string_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => {
            let t = js_trim(s);
            if t.is_empty() {
                vec![]
            } else {
                vec![t.to_owned()]
            }
        }
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| js_trim(&js_string(x)).to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => vec![],
    }
}

/// `normalizeCriteria`: entries with a non-empty criterion and a boolean `met`.
fn criteria_of(v: Option<&Value>) -> Option<Vec<CriterionVerdict>> {
    let list: Vec<CriterionVerdict> = v?
        .as_array()?
        .iter()
        .filter_map(|x| {
            let criterion = js_trim(x.get("criterion")?.as_str()?);
            let met = x.get("met")?.as_bool()?;
            (!criterion.is_empty()).then(|| CriterionVerdict {
                criterion: criterion.to_owned(),
                met,
                evidence: x
                    .get("evidence")
                    .and_then(Value::as_str)
                    .map_or("", js_trim)
                    .to_owned(),
            })
        })
        .collect();
    (!list.is_empty()).then_some(list)
}

/// A JSON number as JavaScript holds it: an integral float is an integer.
fn retry_count(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_number) {
        Some(n) => match n.as_f64() {
            #[allow(clippy::cast_possible_truncation)] // integral and in range
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 => {
                json!(f as i64)
            }
            _ => Value::Number(n.clone()),
        },
        None => json!(0),
    }
}

/// `pick`: the first alias present with a non-null value.
fn pick<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| obj.get(*k).filter(|v| !v.is_null()))
}

/// `verdictFenceBodies`: bodies of fenced blocks that may hold a verdict.
#[must_use]
pub fn verdict_fence_bodies(output: &str) -> Vec<String> {
    FENCE
        .find_all(output)
        .iter()
        .filter(|m| VERDICT_FENCE_TAG.test(m.group(1).map_or("", |r| &output[r])))
        .map(|m| js_trim(m.group(2).map_or("", |r| &output[r])).to_owned())
        .collect()
}

/// `aliasVerdict`: a structured verdict under other field names, or `None`.
#[must_use]
pub fn alias_verdict(raw: &Value) -> Option<QaResult> {
    let obj = raw.as_object()?;
    let passed = match pick(obj, &VERDICT_KEYS)? {
        Value::Bool(b) => *b,
        Value::String(s) if PASS_WORDS.test(js_trim(s)) => true,
        Value::String(s) if FAIL_WORDS.test(js_trim(s)) => false,
        _ => return None,
    };
    let speaks_audit = AUDIT_VOCAB_KEYS
        .iter()
        .any(|k| obj.get(*k).is_some_and(|v| !v.is_null()));
    let has_issues = pick(obj, &ISSUE_KEYS).is_some();
    if !(speaks_audit || (!passed && has_issues)) {
        return None;
    }
    Some(QaResult {
        retry_count: retry_count(obj.get("retryCount")),
        confidence: confidence_of(pick(obj, &["confidence", "certainty"])),
        what_i_did_not_check: Some(string_list(pick(obj, &NOT_CHECKED_KEYS))),
        criteria: criteria_of(pick(obj, &["criteria", "acceptanceCriteria", "acceptance"])),
        ..QaResult::new(
            passed,
            string_list(pick(obj, &ISSUE_KEYS)),
            pick(obj, &FEEDBACK_KEYS)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            "json",
        )
    })
}

fn parse_confidence(text: &str) -> Option<String> {
    CONFIDENCE.group(text, 1).map(str::to_lowercase)
}

/// `parseQAResult`: strict JSON, alias block, inline `"passed"`, then prose.
#[must_use]
pub fn parse_qa_result(output: &str) -> Option<QaResult> {
    let mut candidates = verdict_fence_bodies(output);
    let fenced = candidates.len();
    candidates.push(js_trim(output).to_owned());
    let parsed: Vec<Option<Value>> = candidates
        .iter()
        .map(|c| serde_json::from_str(c).ok())
        .collect();
    for v in parsed.iter().flatten() {
        if let Some(passed) = v.get("passed").and_then(Value::as_bool) {
            return Some(QaResult {
                retry_count: retry_count(v.get("retryCount")),
                confidence: confidence_of(v.get("confidence")),
                what_i_did_not_check: Some(string_list(v.get("whatIDidNotCheck"))),
                criteria: criteria_of(v.get("criteria")),
                ..QaResult::new(
                    passed,
                    // ponytail: non-string entries become their join text; Node keeps them raw.
                    v.get("issues")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().map(js_string).collect())
                        .unwrap_or_default(),
                    v.get("feedback")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    "json",
                )
            });
        }
    }
    // Tier 1b: the LAST fenced alias block wins, then the bare output.
    let order = (0..fenced).rev().chain(fenced..parsed.len());
    for i in order {
        if let Some(alias) = parsed[i].as_ref().and_then(alias_verdict) {
            return Some(alias);
        }
    }
    if let Some(p) = INLINE_PASSED.group(output, 1) {
        let issues = INLINE_ISSUES
            .group(output, 1)
            .map_or_else(Vec::new, |list| {
                list.split(',')
                    .map(|s| EDGE_QUOTES.replace_all(js_trim(s), |_| String::new()))
                    .filter(|s| !s.is_empty())
                    .collect()
            });
        let feedback = INLINE_FEEDBACK
            .group(output, 1)
            .unwrap_or_else(|| js_slice(output, 0, 2000))
            .to_owned();
        return Some(QaResult {
            confidence: parse_confidence(output),
            ..QaResult::new(p == "true", issues, feedback, "inline")
        });
    }
    let prose = parse_prose_verdict(output);
    if prose.is_none() {
        tracing::debug!(
            output = js_slice(output, 0, 200),
            "Could not parse QA validation output (no JSON, no prose verdict)"
        );
    }
    prose
}

/// `parseProseVerdict`: PASS/FAIL wording; a negative wins.
#[must_use]
pub fn parse_prose_verdict(output: &str) -> Option<QaResult> {
    let negative = NEGATIVE.iter().any(|r| r.test(output));
    let positive = POSITIVE.iter().any(|r| r.test(output));
    if !negative && !positive {
        return None;
    }
    let passed = !negative;
    let issues = if passed {
        vec![]
    } else {
        ISSUES_SECTION
            .group(output, 1)
            .map(|section| {
                section
                    .split('\n')
                    .map(|l| js_trim(&ISSUE_BULLET.replace_all(l, |_| String::new())).to_owned())
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .take(20)
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(QaResult {
        confidence: parse_confidence(output),
        ..QaResult::new(
            passed,
            issues,
            js_slice(output, 0, 2000).to_owned(),
            "prose",
        )
    })
}

// ── Audit coverage ──────────────────────────────────────────────────────

/// One completed stage an auditor is accountable for (`AuditScopeStage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditScopeStage {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    #[serde(default)]
    pub produces_artifacts: bool,
}

/// `auditScopeBefore`: the producers before the auditor at `qa_index`, plus
/// any stage that handed off with low confidence.
#[must_use]
pub fn audit_scope_before(
    qa_index: usize,
    names: &[String],
    produces_artifacts: &[bool],
    confidence_by_index: &HashMap<i64, String, impl std::hash::BuildHasher>,
) -> Vec<AuditScopeStage> {
    names
        .iter()
        .take(qa_index)
        .enumerate()
        .filter_map(|(k, name)| {
            let confidence = i64::try_from(k)
                .ok()
                .and_then(|k| confidence_by_index.get(&k).cloned());
            let produces = produces_artifacts.get(k).copied().unwrap_or(false);
            (produces || confidence.as_deref() == Some("low")).then(|| AuditScopeStage {
                name: name.clone(),
                confidence,
                produces_artifacts: produces,
            })
        })
        .collect()
}

fn coverage_scope(scope: &[AuditScopeStage]) -> Vec<&AuditScopeStage> {
    scope.iter().filter(|s| s.produces_artifacts).collect()
}

/// `normalizeForMatch`: lowercase, non-alphanumeric runs to one space.
fn normalize_for_match(text: &str) -> String {
    text.to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn uncovered_stages<'a>(
    verdict: &QaResult,
    scope: impl IntoIterator<Item = &'a AuditScopeStage>,
) -> Vec<String> {
    let mut parts = vec![verdict.feedback.as_str()];
    parts.extend(verdict.issues.iter().map(String::as_str));
    let haystack = normalize_for_match(&parts.join(" \n "));
    scope
        .into_iter()
        .filter(|s| {
            let needle = normalize_for_match(&s.name);
            !needle.is_empty() && !haystack.contains(&needle)
        })
        .map(|s| s.name.clone())
        .collect()
}

fn unaddressed_doubt(verdict: &QaResult, scope: &[AuditScopeStage]) -> Vec<String> {
    uncovered_stages(
        verdict,
        scope
            .iter()
            .filter(|s| s.confidence.as_deref() == Some("low") && !s.produces_artifacts),
    )
}

fn thin_verdict_reasons(verdict: &QaResult) -> Vec<String> {
    if !verdict.passed || !verdict.is_json() {
        return vec![];
    }
    let mut reasons = vec![];
    if verdict
        .what_i_did_not_check
        .as_ref()
        .is_none_or(Vec::is_empty)
    {
        reasons.push("the verdict passed without stating what it did NOT check. List it in \"whatIDidNotCheck\" — an explicit \"nothing, the change is trivial\" is a valid entry, an empty list is not.".to_owned());
    }
    if verdict.confidence.is_none() {
        reasons.push("the verdict passed without a usable confidence. State \"high\", \"medium\" or \"low\" — an honest \"low\" is welcome, it routes follow-up work rather than counting against you.".to_owned());
    }
    reasons
}

fn text_matches(a: &str, b: &str) -> bool {
    const MIN_TEXT_MATCH: usize = 6;
    if a.len() < MIN_TEXT_MATCH || b.len() < MIN_TEXT_MATCH {
        return !a.is_empty() && a == b;
    }
    format!(" {a} ").contains(&format!(" {b} ")) || format!(" {b} ").contains(&format!(" {a} "))
}

fn numbered_label(text: &str) -> Option<usize> {
    let norm = normalize_for_match(text);
    let n: usize = NUMBERED
        .group(&norm, 1)
        .or_else(|| HASH_NUMBERED.group(js_trim(text), 1))?
        .parse()
        .ok()?;
    n.checked_sub(1)
}

/// `matchCriteria`: each required criterion's entry; one entry answers one.
fn match_criteria<'a>(
    verdict: &'a QaResult,
    acceptance: &[String],
) -> Vec<Option<&'a CriterionVerdict>> {
    let entries: &[CriterionVerdict] = verdict.criteria.as_deref().unwrap_or_default();
    let mut used = HashSet::new();
    let mut by: HashMap<usize, usize> = HashMap::new();
    for (e, entry) in entries.iter().enumerate() {
        if let Some(n) = numbered_label(&entry.criterion)
            && n < acceptance.len()
            && !by.contains_key(&n)
            && !used.contains(&e)
        {
            by.insert(n, e);
            used.insert(e);
        }
    }
    for (c, criterion) in acceptance.iter().enumerate() {
        if by.contains_key(&c) {
            continue;
        }
        let needle = normalize_for_match(criterion);
        if let Some(e) = (0..entries.len()).find(|i| {
            !used.contains(i) && text_matches(&needle, &normalize_for_match(&entries[*i].criterion))
        }) {
            by.insert(c, e);
            used.insert(e);
        }
    }
    if entries.len() == acceptance.len() {
        for c in 0..acceptance.len() {
            if !by.contains_key(&c) && !used.contains(&c) {
                by.insert(c, c);
                used.insert(c);
            }
        }
    }
    (0..acceptance.len())
        .map(|c| by.get(&c).map(|e| &entries[*e]))
        .collect()
}

fn unmet_criteria(verdict: &QaResult, acceptance: &[String]) -> Vec<String> {
    match_criteria(verdict, acceptance)
        .iter()
        .zip(acceptance)
        .filter(|(e, _)| e.is_some_and(|e| !e.met))
        .map(|(_, c)| c.clone())
        .collect()
}

fn quoted(list: &[&String]) -> String {
    list.iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

fn criteria_reasons(verdict: &QaResult, acceptance: &[String]) -> Vec<String> {
    if !verdict.passed || acceptance.is_empty() {
        return vec![];
    }
    if !verdict.is_json() {
        return vec![format!(
            "this item has {} acceptance criteria and the verdict was not a readable `json` block, so none of them is accounted for. Emit the block, with a \"criteria\" entry per criterion, as valid JSON.",
            acceptance.len()
        )];
    }
    let matched = match_criteria(verdict, acceptance);
    let mut reasons = vec![];
    let missing: Vec<&String> = matched
        .iter()
        .zip(acceptance)
        .filter(|(e, _)| e.is_none())
        .map(|(_, c)| c)
        .collect();
    if !missing.is_empty() {
        reasons.push(format!(
            "the verdict passed without reporting {} acceptance criterion/criteria: {}. Add one \"criteria\" entry per criterion with met true/false and the evidence you used.",
            missing.len(),
            quoted(&missing)
        ));
    }
    let unevidenced: Vec<&String> = matched
        .iter()
        .zip(acceptance)
        .filter(|(e, _)| e.is_some_and(|e| e.met && js_trim(&e.evidence).is_empty()))
        .map(|(_, c)| c)
        .collect();
    if !unevidenced.is_empty() {
        reasons.push(format!(
            "{} criterion/criteria marked met with no evidence: {}. Say what you ran or read to decide.",
            unevidenced.len(),
            quoted(&unevidenced)
        ));
    }
    reasons
}

/// `auditVerdictFailure`: why a PASS is not accountable, every fault at once.
fn audit_verdict_failure(
    verdict: &QaResult,
    scope: &[AuditScopeStage],
    acceptance: &[String],
) -> Option<String> {
    if !verdict.passed {
        return None;
    }
    let mut reasons = vec![];
    let uncovered = uncovered_stages(verdict, coverage_scope(scope));
    if !uncovered.is_empty() {
        reasons.push(format!(
            "the verdict passed without addressing {} audited stage(s): {}. Name each stage you checked and what you checked about it — a pass that does not account for the work it covers is a rubber stamp.",
            uncovered.len(),
            uncovered.join(", ")
        ));
    }
    let doubted = unaddressed_doubt(verdict, scope);
    if !doubted.is_empty() {
        reasons.push(format!(
            "{} stage(s) handed off with LOW confidence and the verdict never addresses them: {}. Say what you did about each — passing over a stage that told you it was unsure is how doubt gets inherited silently.",
            doubted.len(),
            doubted.join(", ")
        ));
    }
    reasons.extend(thin_verdict_reasons(verdict));
    reasons.extend(criteria_reasons(verdict, acceptance));
    (!reasons.is_empty()).then(|| reasons.join(" Also: "))
}

/// `auditFault`: `report` when only the auditor's self-description is
/// missing (a verdict repair), else `coverage` (a real re-audit).
fn audit_fault(
    verdict: &QaResult,
    scope: &[AuditScopeStage],
    acceptance: &[String],
    prose_says_fail: bool,
) -> Option<&'static str> {
    audit_verdict_failure(verdict, scope, acceptance)?;
    let needs_look = prose_says_fail
        || !uncovered_stages(verdict, coverage_scope(scope)).is_empty()
        || !unaddressed_doubt(verdict, scope).is_empty()
        || !criteria_reasons(verdict, acceptance).is_empty();
    Some(if needs_look { "coverage" } else { "report" })
}

// ── The gate ────────────────────────────────────────────────────────────

/// Where a verdict's evidence rows are filed (`gateQaVerdict`'s `evidence`).
#[derive(Debug, Clone, Default)]
pub struct GateScope {
    /// `item:<id>:node:<key>` or `run:node:<key>`.
    pub check_scope: Option<String>,
    /// Which verdict repair produced this reply; 0 or `None` for a first answer.
    pub repair_attempt: Option<u32>,
}

/// One `verification_evidence` row the gate records.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvidenceRow {
    pub kind: &'static str,
    pub passed: bool,
    pub confidence: Option<String>,
    pub detail: Value,
}

/// The gate's answer: the verdict to route on and the rows to record.
#[derive(Debug, Clone, PartialEq)]
pub struct GateOutcome {
    pub verdict: QaResult,
    pub evidence: Vec<EvidenceRow>,
}

fn detail(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

/// `gateQaVerdict` on a QA stage's reply (handoff block already stripped).
///
/// `decide` is the decision model (`applyDecisionQaVerdict`): given the
/// report's last 12 000 units it returns the probability that the report
/// approves the work, or `None` when no decision model is bound. It is only
/// asked about a passing verdict.
#[allow(clippy::too_many_lines)] // one port of one Node function, kept in its order
pub async fn gate_qa_verdict<F, Fut>(
    output: &str,
    scope: &[AuditScopeStage],
    acceptance: &[String],
    at: &GateScope,
    decide: F,
) -> GateOutcome
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Option<f64>>,
{
    let repair = at.repair_attempt.filter(|n| *n > 0);
    let names: Vec<&str> = coverage_scope(scope)
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    let mut evidence = vec![];
    let push_common = |pairs: &mut Vec<(&str, Value)>| {
        if let Some(n) = repair {
            pairs.push(("repairAttempt", json!(n)));
        }
    };
    let Some(mut parsed) = parse_qa_result(output) else {
        tracing::warn!("QA stage emitted no parseable verdict — treating as an audit-gate failure");
        let mut pairs = vec![
            ("reason", json!(UNPARSEABLE_REASON)),
            ("source", json!("unparseable")),
            ("fault", json!("report")),
        ];
        push_common(&mut pairs);
        pairs.push(("scope", json!(names)));
        if let Some(c) = &at.check_scope {
            pairs.push(("checkScope", json!(c)));
        }
        evidence.push(EvidenceRow {
            kind: "audit_coverage",
            passed: false,
            confidence: None,
            detail: detail(pairs),
        });
        let mut verdict = QaResult::new(
            false,
            vec![UNPARSEABLE_REASON.to_owned()],
            UNPARSEABLE_REASON.to_owned(),
            "json",
        );
        verdict.source = None;
        verdict.audit_gate_failed = Some(true);
        verdict.audit_gate_reason = Some("unparseable");
        return GateOutcome { verdict, evidence };
    };

    // applyDecisionQaVerdict: a confident blocking finding rejects a pass.
    if parsed.passed
        && decide(js_tail(output, 12_000).to_owned())
            .await
            .is_some_and(|p| p < 0.5)
    {
        parsed.passed = false;
        parsed.issues.push(DECISION_REJECTION.to_owned());
    }

    let unmet = if parsed.passed && parsed.is_json() {
        unmet_criteria(&parsed, acceptance)
    } else {
        vec![]
    };
    if !unmet.is_empty() {
        parsed.passed = false;
        parsed
            .issues
            .extend(unmet.iter().map(|c| format!("{UNMET_CRITERION_PREFIX}{c}")));
    }

    let mut qa = vec![];
    if let Some(c) = &at.check_scope {
        qa.push(("checkScope", json!(c)));
    }
    qa.push(("issues", json!(parsed.issues)));
    qa.push(("feedback", json!(parsed.feedback)));
    qa.push(("retryCount", parsed.retry_count.clone()));
    if let Some(c) = &parsed.criteria {
        qa.push(("criteria", json!(c)));
    }
    evidence.push(EvidenceRow {
        kind: "qa_verdict",
        passed: parsed.passed,
        confidence: parsed.confidence.clone(),
        detail: detail(qa),
    });

    let failure = audit_verdict_failure(&parsed, scope, acceptance);
    if !parsed.passed {
        return GateOutcome {
            verdict: parsed,
            evidence,
        };
    }
    let uncovered = uncovered_stages(&parsed, coverage_scope(scope));
    let doubted = unaddressed_doubt(&parsed, scope);
    let prose_says_fail = parse_prose_verdict(output).is_some_and(|p| !p.passed);
    let fault = audit_fault(&parsed, scope, acceptance, prose_says_fail);

    let mut pairs = vec![];
    if let Some(c) = &at.check_scope {
        pairs.push(("checkScope", json!(c)));
    }
    pairs.push(("scope", json!(names)));
    pairs.push((
        "doubtScope",
        json!(
            scope
                .iter()
                .filter(|s| s.confidence.as_deref() == Some("low"))
                .map(|s| &s.name)
                .collect::<Vec<_>>()
        ),
    ));
    pairs.push(("uncovered", json!(uncovered)));
    pairs.push(("unaddressedDoubt", json!(doubted)));
    pairs.push(("source", json!(parsed.source.unwrap_or("unknown"))));
    pairs.push((
        "whatIDidNotCheck",
        json!(parsed.what_i_did_not_check.clone().unwrap_or_default()),
    ));
    if !acceptance.is_empty() {
        pairs.push(("acceptance", json!(acceptance)));
        pairs.push((
            "criteria",
            json!(parsed.criteria.clone().unwrap_or_default()),
        ));
    }
    if let Some(f) = &failure {
        pairs.push(("reason", json!(f)));
        pairs.push(("fault", json!(fault)));
    }
    push_common(&mut pairs);
    evidence.push(EvidenceRow {
        kind: "audit_coverage",
        passed: failure.is_none(),
        confidence: parsed.confidence.clone(),
        detail: detail(pairs),
    });

    let Some(failure) = failure else {
        if !parsed.is_json() {
            tracing::warn!(
                source = parsed.source.unwrap_or("unknown"),
                "Audit gate passed a verdict that never reached the structured tier — thin-verdict rules did not apply"
            );
        }
        return GateOutcome {
            verdict: parsed,
            evidence,
        };
    };
    let feedback = format!(
        "Your PASS verdict was rejected: {failure}\n\n{}",
        parsed.feedback
    );
    parsed.passed = false;
    parsed.audit_gate_failed = Some(true);
    parsed.audit_gate_reason = Some(fault.unwrap_or("coverage"));
    js_trim(&feedback).clone_into(&mut parsed.feedback);
    parsed.issues.push(failure);
    GateOutcome {
        verdict: parsed,
        evidence,
    }
}

// ── Prompts ─────────────────────────────────────────────────────────────

/// `qaCriteriaInstruction`: the `criteria` field for the item's criteria.
#[must_use]
pub fn qa_criteria_instruction(acceptance: &[String]) -> String {
    if acceptance.is_empty() {
        return String::new();
    }
    let list = acceptance
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{}. {c}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "

ACCEPTANCE CRITERIA for this item — your verdict object MUST also carry a \"criteria\" array with ONE entry per criterion below, in this order:

    \"criteria\": [{{ \"criterion\": <the criterion>, \"met\": <true|false>, \"evidence\": <what you ran or read to decide: a command and its exit code, a file:line> }}]

{list}

A criterion you could not check is \"met\": false with the reason as its evidence. `passed` is false if ANY criterion is not met."
    )
}

/// `withQaVerdictContract`: a QA stage's input inside the verdict contract.
#[must_use]
pub fn with_qa_verdict_contract(
    input: &str,
    rejection: Option<&str>,
    acceptance: &[String],
) -> String {
    let rejected = rejection
        .filter(|r| !r.is_empty())
        .map(|r| format!("YOUR PREVIOUS VERDICT WAS REJECTED — {r}\n\n---\n\n"))
        .unwrap_or_default();
    format!(
        "{QA_VERDICT_JSON_LEAD}{rejected}{input}{QA_VERDICT_JSON_INSTRUCTION}{}",
        qa_criteria_instruction(acceptance)
    )
}

/// `qaVerdictCorrectionInput`: ask the auditor for the verdict block alone.
#[must_use]
pub fn qa_verdict_correction_input(
    report: &str,
    reason: &str,
    hands_off: bool,
    acceptance: &[String],
) -> String {
    let reply = if hands_off {
        "the corrected verdict block and the handoff block, and nothing else"
    } else {
        "the corrected verdict block, nothing else"
    };
    format!(
        "Your audit REPORT below was rejected — not the work you audited, and not your conclusion. The reason:\n\n{reason}\n\nDo NOT re-run the audit, re-read the code, or run any commands: nothing has changed since you wrote this, and your findings stand. Fix ONLY the reported problem and reply with {reply}.\n\n--- YOUR PREVIOUS REPORT ---\n{report}\n--- END OF REPORT ---\n{}{QA_VERDICT_JSON_INSTRUCTION}{}",
        if hands_off {
            HANDOFF_EMIT_INSTRUCTION
        } else {
            ""
        },
        qa_criteria_instruction(acceptance)
    )
}

/// `incompleteAttemptNote`: prepended to a re-run of an interrupted attempt.
#[must_use]
pub fn incomplete_attempt_note(text: &str) -> String {
    let progress = strip_pipeline_control_blocks(text);
    format!(
        "INCOMPLETE — this stage attempt was interrupted before it finished. What it had reported so far (progress only, not a result; check the workspace for what actually happened before relying on it, and do not repeat side effects that already took place):\n<incomplete-output>\n{}\n</incomplete-output>",
        js_tail(&progress, 8000)
    )
}

// ── Attempt ledger ──────────────────────────────────────────────────────

/// One QA-judged attempt at a plan item (`QaAttempt`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QaAttempt {
    /// 1-based visit of the auditor for this item.
    pub attempt: u32,
    pub passed: bool,
    pub criteria_met: usize,
    pub criteria_total: usize,
    pub issues: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

/// `attemptFromVerdict`: a ledger entry from a verdict the gate settled.
#[must_use]
pub fn attempt_from_verdict(
    verdict: &QaResult,
    acceptance: &[String],
    attempt: u32,
    head: Option<String>,
) -> QaAttempt {
    QaAttempt {
        attempt,
        passed: verdict.passed,
        criteria_met: match_criteria(verdict, acceptance)
            .iter()
            .filter(|e| e.is_some_and(|e| e.met))
            .count(),
        criteria_total: acceptance.len(),
        issues: verdict
            .issues
            .iter()
            .filter(|i| !i.starts_with(UNMET_CRITERION_PREFIX))
            .count(),
        head: head.filter(|h| !h.is_empty()),
    }
}

/// `bestAttempt`'s order: passing, most criteria met, fewest issues.
fn rank(a: &QaAttempt) -> (bool, usize, std::cmp::Reverse<usize>) {
    (a.passed, a.criteria_met, std::cmp::Reverse(a.issues))
}

fn summary(a: &QaAttempt) -> String {
    let criteria = if a.criteria_total > 0 {
        format!("{}/{} criteria met, ", a.criteria_met, a.criteria_total)
    } else {
        String::new()
    };
    format!(
        "{criteria}{} issue{}",
        a.issues,
        if a.issues == 1 { "" } else { "s" }
    )
}

fn commit(a: &QaAttempt) -> String {
    a.head
        .as_deref()
        .map(|h| format!(" (commit {h})"))
        .unwrap_or_default()
}

/// `describeBestAttempt`: a line for the escalation when an EARLIER attempt
/// beat the last one; empty when the last is the best (ties go to the later).
#[must_use]
pub fn describe_best_attempt(attempts: &[QaAttempt]) -> String {
    let Some(last) = attempts.last() else {
        return String::new();
    };
    let Some((best_i, best)) =
        attempts
            .iter()
            .enumerate()
            .fold(
                None,
                |best: Option<(usize, &QaAttempt)>, (i, a)| match best {
                    Some((_, b)) if rank(a) < rank(b) => best,
                    _ => Some((i, a)),
                },
            )
    else {
        return String::new();
    };
    if best_i == attempts.len() - 1 {
        return String::new();
    }
    format!(
        "Best attempt so far was #{}{}: {}. The latest, #{}{}, is worse: {}.",
        best.attempt,
        commit(best),
        summary(best),
        last.attempt,
        commit(last),
        summary(last)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_compiles() {
        let singles = [
            &FENCE,
            &VERDICT_FENCE_TAG,
            &PASS_WORDS,
            &FAIL_WORDS,
            &CONFIDENCE,
            &INLINE_PASSED,
            &INLINE_ISSUES,
            &INLINE_FEEDBACK,
            &EDGE_QUOTES,
            &ISSUES_SECTION,
            &ISSUE_BULLET,
            &NUMBERED,
            &HASH_NUMBERED,
        ];
        assert!(singles.iter().all(|r| r.compiled()));
        assert!(
            NEGATIVE
                .iter()
                .chain(POSITIVE.iter())
                .all(JsRegex::compiled)
        );
    }

    /// The decision model is not bound in the Node peer, so its rejection is
    /// checked here: a confident "blocking issues" answer turns a pass into a
    /// failure with Node's issue text; an unsure or absent answer does not.
    #[tokio::test]
    async fn decision_model_rejects_a_confident_blocking_finding() {
        let pass = "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"ok\", \"whatIDidNotCheck\": [\"x\"], \"confidence\": \"high\"}\n```";
        let at = GateScope::default();
        let rejected = gate_qa_verdict(pass, &[], &[], &at, |_| async { Some(0.2) }).await;
        assert!(!rejected.verdict.passed);
        assert_eq!(rejected.verdict.issues, vec![DECISION_REJECTION.to_owned()]);
        assert_eq!(
            rejected.evidence.len(),
            1,
            "a failed verdict records no coverage row"
        );
        for p in [None, Some(0.5), Some(0.9)] {
            let kept = gate_qa_verdict(pass, &[], &[], &at, |_| async move { p }).await;
            assert!(kept.verdict.passed, "{p:?}");
        }
    }
}
