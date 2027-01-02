//! The judge (src/core/memory/judge.ts): for each verified candidate, embed
//! it, find the nearest live memory of the same fact type, and ADD, UPDATE
//! (supersede), DELETE (retire as contradicted) or NOOP (mark a tentative
//! fact observed when the owner said it in another message).
//!
//! PII is redacted from the candidate first (confidence −0.2, floor 0.5). A
//! nearest memory under [`JUDGE_RELEVANCE_FLOOR`] is no match (ADD without
//! asking); a verbatim restatement is NOOP without asking. Otherwise the
//! decision model answers when it is bound and confident (Node's
//! `preferDecision`, site `memory.judge`, live), else the `background` model
//! (the LLM judge), which fails closed to NOOP unless `fail_on_error`.

use std::future::Future;

use octipus_models::workspace::ResolveError;
use octipus_rag::EmbeddingModel;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;

use crate::Error;
use crate::background::{BackgroundCall, background_model, model_for};
use crate::extractor::{CandidateFact, strip_fences};
use crate::pii::filter_pii;
use crate::quote_basis::{Verified, stored_quote};
use crate::repository::{
    MemoryAccessScope, NewMemoryRecord, ScoredMemory, mark_observed, search_similar, soft_delete,
    supersede,
};
use crate::text::{is_js_space, js_slice};

/// A verified candidate (`VerifiedFact`).
pub type VerifiedFact = Verified<CandidateFact>;

/// `JudgeAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum JudgeAction {
    Add,
    Update,
    Delete,
    Noop,
}

impl JudgeAction {
    /// The label Node uses (`ADD`, ...), or `None` for anything else.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "ADD" => Some(Self::Add),
            "UPDATE" => Some(Self::Update),
            "DELETE" => Some(Self::Delete),
            "NOOP" => Some(Self::Noop),
            _ => None,
        }
    }
}

/// `JUDGE_RELEVANCE_FLOOR`: cosine similarity under which the nearest memory
/// is unrelated to the candidate.
pub const JUDGE_RELEVANCE_FLOOR: f64 = 0.5;

/// The judge's instructions after the security preamble
/// (`JUDGE_SYSTEM_PROMPT` = `${SECURITY_PREAMBLE}\n\n` + this).
pub const JUDGE_INSTRUCTIONS: &str = r#"You are a memory judge. Given a NEW candidate fact about a user and the
single CLOSEST existing fact already stored, choose exactly one action:

  ADD    — the candidate is genuinely new information, not redundant with
           the existing fact. Use when the existing fact is unrelated or
           the list is empty.
  UPDATE — the candidate refines, contradicts, or replaces the existing
           fact (e.g. they used to prefer X, now prefer Y; corrected
           location; revised relationship).
  DELETE — the candidate explicitly negates the existing fact and the
           user wants it forgotten (e.g. "actually, I don't work at Acme
           anymore" with no replacement fact).
  NOOP   — the candidate restates the existing fact with no new
           information.

Output ONLY valid JSON, no prose, no markdown fences:

{ "action": "ADD" | "UPDATE" | "DELETE" | "NOOP" }"#;

/// `JUDGE_SYSTEM_PROMPT`.
#[must_use]
pub fn judge_system_prompt(security_preamble: &str) -> String {
    format!("{security_preamble}\n\n{JUDGE_INSTRUCTIONS}")
}

/// `parseJudgeAction`: `{ "action": ... }` in any case, fences allowed.
#[must_use]
pub fn parse_judge_action(raw: &str) -> Option<JudgeAction> {
    let obj: Value = serde_json::from_str(strip_fences(raw)).ok()?;
    JudgeAction::from_label(&obj.get("action")?.as_str()?.to_uppercase())
}

/// `relevantClosest`: the nearest memory, or `None` when it is too far away
/// to be about the same thing.
#[must_use]
pub fn relevant_closest(nearest: Option<ScoredMemory>) -> Option<ScoredMemory> {
    nearest.filter(|n| n.similarity >= JUDGE_RELEVANCE_FLOOR)
}

/// What the judge needs from models. Errors are text (logged, or returned
/// with `fail_on_error`).
pub trait JudgeModels: Sync {
    /// `EmbeddingService.generateEmbedding(text)` (document side): the dedup
    /// probe and the vector stored with the row.
    fn embed(&self, text: &str) -> impl Future<Output = Result<Vec<f64>, String>> + Send;

    /// The decision model's `action` for (candidate, existing) at site
    /// `memory.judge` (sensitivity personal, min confidence 0.85): the chosen
    /// label when the model is bound, allowed and confident; `None` otherwise,
    /// and the LLM judge decides.
    fn decide(
        &self,
        candidate: &CandidateFact,
        existing: &ScoredMemory,
    ) -> impl Future<Output = Option<String>> + Send;

    /// Send one background completion; the reply text.
    fn complete(&self, call: BackgroundCall)
    -> impl Future<Output = Result<String, String>> + Send;
}

/// `JudgeContext`.
#[derive(Debug, Clone, Default)]
pub struct JudgeContext {
    /// Background receipts must tell failed writes from deliberate NOOPs.
    pub fail_on_error: bool,
    pub user_id: String,
    /// Where the fact is kept.
    pub workspace_id: Option<String>,
    /// The workspace of the conversation, whose model judges; `None` for a
    /// conversation without one: the general model.
    pub model_workspace_id: Option<String>,
    pub agent_scope: Option<String>,
}

/// The nearest memory at the time of the decision.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Matched {
    pub id: String,
    pub content: String,
    pub similarity: f64,
}

/// `JudgeOutcome`.
#[derive(Debug, Clone, PartialEq)]
pub struct JudgeOutcome {
    pub action: JudgeAction,
    /// The candidate after PII redaction.
    pub candidate: VerifiedFact,
    /// The row written (ADD, UPDATE) or retired (DELETE).
    pub memory_id: Option<String>,
    pub matched_against: Option<Matched>,
}

/// `redactPII`: redact, do not drop; a redacted fact is less certain.
fn redact_pii(mut v: VerifiedFact) -> VerifiedFact {
    let (filtered, types) = filter_pii(&v.candidate.content);
    if !types.is_empty() {
        v.candidate.content = filtered;
        v.candidate.confidence = (v.candidate.confidence - 0.2).max(0.5);
    }
    v
}

/// The verbatim guard's `s.toLowerCase().replace(/\s+/g, ' ').trim()`.
fn norm(s: &str) -> String {
    s.to_lowercase()
        .split(is_js_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `llmJudge`: the `background` model, NOOP when none is bound, the call
/// fails or the reply is not an action — errors instead with `fail_on_error`.
/// A model the workspace sets but nobody can use is always an error.
async fn llm_judge<M: JudgeModels>(
    db: &PgPool,
    models: &M,
    security_preamble: &str,
    candidate: &CandidateFact,
    closest: &ScoredMemory,
    ctx: &JudgeContext,
) -> Result<JudgeAction, Error> {
    let model = background_model(db, &ctx.user_id, ctx.model_workspace_id.as_deref())
        .await
        .map_err(|e| match e {
            ResolveError::Db(e) => Error::Db(e),
            ResolveError::Workspace(why) => Error::Model(why),
        })?;
    let Some(model) = model else {
        if ctx.fail_on_error {
            return Err(Error::Model(
                "No background model configured for memory judge".into(),
            ));
        }
        tracing::debug!(
            "memory.judge: no model bound to the \"background\" topic — defaulting to NOOP"
        );
        return Ok(JudgeAction::Noop);
    };
    let user = format!(
        "CANDIDATE (fact_type={}, confidence={}):\n{}\n\nCLOSEST EXISTING (fact_type={}, confidence={}):\n{}",
        candidate.fact_type,
        candidate.confidence,
        candidate.content,
        closest.row.fact_type,
        closest.row.confidence.0,
        closest.row.content,
    );
    let call = BackgroundCall::new(
        &model,
        judge_system_prompt(security_preamble),
        user,
        50,
        &ctx.user_id,
    );
    match models.complete(call).await {
        Ok(reply) => match parse_judge_action(&reply) {
            Some(action) => Ok(action),
            None if ctx.fail_on_error => {
                Err(Error::Model("Memory judge returned invalid output".into()))
            }
            None => Ok(JudgeAction::Noop),
        },
        Err(err) if ctx.fail_on_error => Err(Error::Model(err)),
        Err(err) => {
            tracing::warn!(%err, "memory.judge: LLM call failed — defaulting to NOOP");
            Ok(JudgeAction::Noop)
        }
    }
}

/// `decide`: ADD without a match; the confident decision model; else the LLM judge.
async fn decide<M: JudgeModels>(
    db: &PgPool,
    models: &M,
    security_preamble: &str,
    candidate: &CandidateFact,
    closest: Option<&ScoredMemory>,
    ctx: &JudgeContext,
) -> Result<JudgeAction, Error> {
    let Some(closest) = closest else {
        return Ok(JudgeAction::Add);
    };
    if let Some(action) = models
        .decide(candidate, closest)
        .await
        .as_deref()
        .and_then(JudgeAction::from_label)
    {
        return Ok(action);
    }
    llm_judge(db, models, security_preamble, candidate, closest, ctx).await
}

/// Epoch ms as `toISOString()`.
fn iso(ms: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// The `embedding` topic's model and prefixes (`<model>/<dim>[+p…]`
/// versioning; `unknown` when none is bound).
async fn embedding_model(db: &PgPool) -> Result<EmbeddingModel, Error> {
    let row = model_for(db, "embedding").await?;
    let prefix = |side: &str| {
        row.as_ref()
            .and_then(|r| r.metadata.get("embedPrefixes")?.get(side)?.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    Ok(EmbeddingModel {
        model_id: row
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |r| r.model_id.clone()),
        document_prefix: prefix("document"),
        query_prefix: prefix("query"),
    })
}

/// Persist verified facts on an installation without embeddings. Never infer
/// a replacement from word overlap alone. Users can retire a fact explicitly.
///
/// # Errors
/// Returns database errors to the caller.
pub async fn store_text(
    db: &PgPool,
    candidates: Vec<VerifiedFact>,
    ctx: &JudgeContext,
) -> Result<Vec<JudgeOutcome>, Error> {
    let mut out = Vec::new();
    for candidate in candidates.into_iter().map(redact_pii) {
        let fact = &candidate.candidate;
        let record = NewMemoryRecord {
            user_id: ctx.user_id.clone(),
            workspace_id: ctx.workspace_id.clone(),
            agent_scope: ctx.agent_scope.clone(),
            fact_type: fact.fact_type.clone(),
            content: fact.content.clone(),
            embedding_version: "text".to_owned(),
            embedding: Vec::new(),
            source_message_id: candidate.basis.source_message_ids.first().cloned(),
            source_quote: Some(stored_quote(&candidate.basis.quote)),
            kind: fact.kind.map(str::to_owned),
            status: Some(candidate.status.to_owned()),
            expires_at: fact.expires_at.and_then(iso),
            confidence: Some(fact.confidence),
            valid_until: None,
        };
        let memory_id = crate::repository::insert_once(db, &record).await?;
        out.push(JudgeOutcome {
            action: if memory_id.is_some() {
                JudgeAction::Add
            } else {
                JudgeAction::Noop
            },
            candidate,
            memory_id,
            matched_against: None,
        });
    }
    Ok(out)
}

/// `judgeAndApply`: decide and write each candidate, in order. Without
/// `fail_on_error`, a failed embedding skips its candidate and a failed
/// write drops its outcome (both logged); with it, either is returned.
///
/// # Errors
/// A failed registry or similarity read (always, as in Node), or with
/// `fail_on_error` any embedding, judge or write failure.
pub async fn judge_and_apply<M: JudgeModels>(
    db: &PgPool,
    models: &M,
    security_preamble: &str,
    candidates: Vec<VerifiedFact>,
    ctx: &JudgeContext,
) -> Result<Vec<JudgeOutcome>, Error> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let embedding = embedding_model(db).await?;
    let scope = MemoryAccessScope {
        user_id: ctx.user_id.clone(),
        agent_scope: ctx.agent_scope.clone(),
        workspace_id: ctx.workspace_id.clone(),
    };
    let mut outcomes = Vec::new();
    for candidate in candidates.into_iter().map(redact_pii) {
        let fact = &candidate.candidate;
        let vector = match models.embed(&fact.content).await {
            Ok(v) => v,
            Err(err) if ctx.fail_on_error => return Err(Error::Model(err)),
            Err(err) => {
                tracing::warn!(%err, fact = js_slice(&fact.content, 60), "memory.judge: embed failed — skipping");
                continue;
            }
        };
        let similar = search_similar(db, &vector, &scope, &fact.fact_type, Some(1)).await?;
        let closest = relevant_closest(similar.into_iter().next());
        let action = match &closest {
            Some(c) if norm(&c.row.content) == norm(&fact.content) => JudgeAction::Noop,
            c => decide(db, models, security_preamble, fact, c.as_ref(), ctx).await?,
        };
        let matched_against = closest.as_ref().map(|c| Matched {
            id: c.row.id.clone(),
            content: c.row.content.clone(),
            similarity: c.similarity,
        });
        let record = NewMemoryRecord {
            user_id: ctx.user_id.clone(),
            workspace_id: ctx.workspace_id.clone(),
            agent_scope: ctx.agent_scope.clone(),
            fact_type: fact.fact_type.clone(),
            content: fact.content.clone(),
            embedding_version: embedding.version(vector.len()),
            embedding: vector,
            source_message_id: candidate.basis.source_message_ids.first().cloned(),
            source_quote: Some(stored_quote(&candidate.basis.quote)),
            kind: fact.kind.map(str::to_owned),
            status: Some(candidate.status.to_owned()),
            expires_at: fact.expires_at.and_then(iso),
            confidence: Some(fact.confidence),
            valid_until: None,
        };
        let applied = apply(db, action, closest.as_ref(), &record, &candidate).await;
        match applied {
            Ok((action, memory_id)) => outcomes.push(JudgeOutcome {
                action,
                candidate,
                memory_id,
                matched_against,
            }),
            Err(err) if ctx.fail_on_error => return Err(err),
            Err(err) => {
                tracing::warn!(%err, ?action, fact = js_slice(&record.content, 60), "memory.judge: apply failed");
            }
        }
    }
    Ok(outcomes)
}

/// Write one decision; the action recorded and the row it names.
async fn apply(
    db: &PgPool,
    action: JudgeAction,
    closest: Option<&ScoredMemory>,
    record: &NewMemoryRecord,
    candidate: &VerifiedFact,
) -> Result<(JudgeAction, Option<String>), Error> {
    match (action, closest) {
        (JudgeAction::Add, _) => {
            let id = crate::repository::insert_once(db, record).await?;
            Ok((
                if id.is_some() {
                    action
                } else {
                    JudgeAction::Noop
                },
                id,
            ))
        }
        (JudgeAction::Update, Some(c)) => Ok((
            action,
            Some(supersede(db, &c.row.id, record, "superseded").await?.id),
        )),
        (JudgeAction::Delete, Some(c)) => {
            // The owner negated it, in words the quote check found.
            soft_delete(db, &c.row.id, Some("contradicted")).await?;
            Ok((action, Some(c.row.id.clone())))
        }
        _ => {
            // The owner said it again in another message: no longer a one-off.
            if let Some(c) = closest
                && c.row.status.as_deref() == Some("tentative")
                && let Some(source) = c.row.source_message_id.as_deref().filter(|s| !s.is_empty())
                && !candidate
                    .basis
                    .source_message_ids
                    .iter()
                    .any(|id| id == source)
            {
                mark_observed(db, &c.row.id).await?;
            }
            Ok((JudgeAction::Noop, None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_actions_like_node() {
        assert_eq!(
            parse_judge_action(r#"{"action":"add"}"#),
            Some(JudgeAction::Add)
        );
        assert_eq!(
            parse_judge_action("```json\n{\"action\":\"Update\"}\n```"),
            Some(JudgeAction::Update)
        );
        assert_eq!(parse_judge_action(r#"{"action":"MERGE"}"#), None);
        assert_eq!(parse_judge_action(r#"{"action":1}"#), None);
        assert_eq!(parse_judge_action("[]"), None);
        assert_eq!(parse_judge_action("NOOP"), None);
    }

    #[test]
    fn verbatim_guard_folds_case_and_space() {
        assert_eq!(norm("  The user\u{a0}likes\n TABS "), "the user likes tabs");
        assert_ne!(norm("likes tabs"), norm("likes tabs."));
    }
}
