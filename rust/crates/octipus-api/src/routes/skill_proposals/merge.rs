//! `POST /api/skills/proposals/{id}/merge` (src/api/routes/skill-proposals.ts):
//! `mergeProposals` → `absorbProposal` → `mergeIntoProposal` and
//! `promoteIfEligible` (src/services/skill-proposal-service.ts,
//! src/services/skill-proposal-merge.ts).
//!
//! The merge model is the `background` topic's row, asked once in JSON
//! mode and billed to the install. An unbound, failing, truncated or
//! malformed model degrades to a count-only merge (`mergeDegraded`).

use std::sync::Arc;

use crate::routes::DecodedParam;
use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use octipus_agent::ChatModel;
use octipus_memory::background::background_model;
use octipus_models::content::Content;
use octipus_models::registry::ModelConfigRow;
use octipus_models::workspace::ResolveError;
use octipus_models::{Message, Request};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::{VIEW_SQL, ViewRow, owner_filter, related_similarity, session_count, views};
use crate::AppState;
use crate::agent_host::KeyedProvider;
use crate::meta_tools::log_job_usage;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, js_trim};
use crate::routes::notes::body_object;

/// `MAX_SOURCE_REFS`.
const MAX_SOURCE_REFS: usize = 50;
/// `MAX_MERGED_CONTENT_CHARS`.
const MAX_MERGED_CONTENT_CHARS: usize = 8000;
/// `DEFAULT_MAX_OUTPUT_TOKENS` (src/db/schema/models.ts).
const DEFAULT_MAX_OUTPUT_TOKENS: i64 = 16_384;
/// `SKILL_PROPOSAL_SIGNALS`, strongest first.
const SIGNALS: [&str; 3] = ["correction", "recovery", "procedure"];

const MERGE_PROMPT: &str = r#"You maintain proposed reusable skills. EXISTING is a proposed skill; INCOMING is a new observation that may be the same skill.
Reply with ONLY a JSON object: {"verdict": "merged" | "unchanged" | "distinct", "description": string, "content": string}.
- "merged": INCOMING adds steps, gotchas or corrections that EXISTING lacks. Return the combined skill: "description" one sentence, "content" markdown with numbered steps. Keep everything in EXISTING that is still right, prefer INCOMING where they conflict, drop instance details (names, ids, paths, secrets). At most 8000 characters.
- "unchanged": INCOMING adds nothing new. "description" and "content" are "".
- "distinct": INCOMING is a different skill. Only when "allowDistinct" is true; otherwise choose "merged" or "unchanged".
Never rename the skill."#;

/// The columns of a `skill_proposals` row the merge reads.
#[derive(Clone)]
pub(super) struct Row {
    pub(super) id: String,
    pub(super) user_id: String,
    /// The workspace it was learned in; its texts are only merged with others
    /// of the same one.
    pub(super) workspace_id: Option<String>,
    pub(super) status: String,
    pub(super) kind: String,
    pub(super) name: String,
    pub(super) description: String,
    pub(super) draft: String,
    pub(super) signal: Option<String>,
    pub(super) source_refs: Vec<String>,
    pub(super) source_ref: Option<String>,
    pub(super) exemplar_count: i32,
    /// What it was learned from, for an observation that is not stored yet.
    pub(super) learned: Option<Content>,
}

pub(super) type RowTuple = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    i32,
    Option<String>,
);

pub(super) const ROW_SQL: &str =
    "SELECT id::text, user_id::text, status::text, kind::text, name, description,
    draft_prompt_template, signal, source_refs::text, source_ref, exemplar_count,
    workspace_id::text FROM skill_proposals";

pub(super) fn row(t: RowTuple) -> Row {
    Row {
        id: t.0,
        user_id: t.1,
        status: t.2,
        kind: t.3,
        name: t.4,
        description: t.5,
        draft: t.6,
        signal: t.7,
        source_refs: serde_json::from_str(&t.8).unwrap_or_default(),
        source_ref: t.9,
        exemplar_count: t.10,
        workspace_id: t.11,
        learned: None,
    }
}

impl Row {
    /// The conversations the proposal was learned from.
    async fn content(&self, db: &PgPool) -> Content {
        match &self.learned {
            Some(content) => content.clone(),
            None => super::proposal_content(db, &self.id).await,
        }
    }
}

fn is_open(status: &str) -> bool {
    matches!(status, "pending" | "candidate")
}

/// `ProposalMergeError` (status by code) or a thrown error (500).
enum MergeError {
    Refused(&'static str, String),
    Failed(Failure),
}

impl From<sqlx::Error> for MergeError {
    fn from(e: sqlx::Error) -> Self {
        Self::Failed(e.into())
    }
}

/// `POST /api/skills/proposals/{id}/merge` with `{ intoId }`.
pub(crate) async fn merge_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    // `t.Object({ intoId: t.String({ minLength: 1 }) })`.
    let into = match body_object(&bytes)?.get("intoId") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return Err(Failure::Validation("body".into())),
    };
    let db = state.db()?;
    let merged = match merge_proposals(&state, db, &id, &into, owner_filter(&principal)).await {
        Ok(m) => m,
        Err(MergeError::Refused(code, message)) => {
            let status = match code {
                "not_found" => StatusCode::NOT_FOUND,
                "not_open" | "protection_level" => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            return Ok(Reply::status(
                status,
                json!({ "error": message, "code": code }),
            ));
        }
        Err(MergeError::Failed(f)) => {
            tracing::error!(err = %f, "Skill proposal merge failed");
            return Ok(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": f.to_string() }),
            ));
        }
    };
    let found: Vec<ViewRow> =
        sqlx::query_as(AssertSqlSafe(format!("{VIEW_SQL} WHERE p.id = $1::uuid")))
            .bind(&merged.proposal)
            .fetch_all(db)
            .await?;
    let proposal = views(found, related_similarity(&state).await)?.pop();
    Ok(Reply::ok(json!({
        "merged": true,
        "verdict": merged.verdict,
        "mergeDegraded": merged.degraded,
        "proposal": proposal,
    })))
}

pub(super) struct Merged {
    verdict: &'static str,
    pub(super) degraded: bool,
    /// The target's id (the merged proposal).
    proposal: String,
    pub(super) promoted: bool,
}

/// `mergeProposals(id, intoId, userId)`.
async fn merge_proposals(
    state: &Arc<AppState>,
    db: &PgPool,
    id: &str,
    into: &str,
    owner: Option<&str>,
) -> Result<Merged, MergeError> {
    let refuse = |code, m: &str| Err(MergeError::Refused(code, m.to_owned()));
    if id == into {
        return refuse("same", "A proposal cannot be merged into itself.");
    }
    if !is_uuid(id) || !is_uuid(into) {
        return refuse("not_found", "proposal not found");
    }
    let rows: Vec<Row> = sqlx::query_as::<_, RowTuple>(AssertSqlSafe(format!(
        "{ROW_SQL} WHERE id IN ($1::uuid, $2::uuid) AND ($3::uuid IS NULL OR user_id = $3::uuid)"
    )))
    .bind(id)
    .bind(into)
    .bind(owner)
    .fetch_all(db)
    .await?
    .into_iter()
    .map(row)
    .collect();
    let (Some(r), Some(target)) = (
        rows.iter().find(|r| r.id == id),
        rows.iter().find(|r| r.id == into),
    ) else {
        return refuse("not_found", "proposal not found");
    };
    if r.kind == "patch" || target.kind == "patch" {
        return refuse("patch", "A patch proposal cannot be merged.");
    }
    if r.user_id != target.user_id {
        return refuse("owner", "The two proposals belong to different users.");
    }
    if r.workspace_id != target.workspace_id {
        return refuse(
            "workspace",
            "The two proposals were learned in different workspaces. Approve or reject them one by one.",
        );
    }
    for p in [r, target] {
        if !is_open(&p.status) {
            return Err(MergeError::Refused(
                "not_open",
                format!(
                    "Proposal {} is {}, not pending or a candidate: nothing merged.",
                    p.id, p.status
                ),
            ));
        }
    }
    match absorb(state, db, r, target, false)
        .await
        .map_err(MergeError::Failed)?
    {
        Absorbed::Merged(m) => Ok(m),
        // allowDistinct is false: the merge model cannot answer distinct.
        Absorbed::Distinct => Err(MergeError::Failed(Failure::internal(
            "merge model answered distinct without allowDistinct",
        ))),
        Absorbed::Refused(why) => Err(MergeError::Refused(
            "protection_level",
            format!("{why} Nothing merged: both proposals stay open."),
        )),
        Absorbed::NotOpen(id) => Err(MergeError::Refused(
            "not_open",
            format!("Proposal {id} is no longer pending or a candidate: nothing merged."),
        )),
    }
}

/// `AbsorbResult`.
pub(super) enum Absorbed {
    Merged(Merged),
    Distinct,
    /// No model may read the two at their protection level; why.
    Refused(String),
    /// The proposal (`row` or `target`) that is no longer open.
    NotOpen(String),
}

/// `absorbProposal(row, target, { allowDistinct })`: `row` is claimed as
/// `merged` first, then folded into `target`; the claim is undone when the
/// merge does not happen.
pub(super) async fn absorb(
    state: &Arc<AppState>,
    db: &PgPool,
    r: &Row,
    target: &Row,
    allow_distinct: bool,
) -> Result<Absorbed, Failure> {
    let claimed: Option<String> = sqlx::query_scalar(
        "UPDATE skill_proposals SET status = 'merged', merged_into_id = $2::uuid
          WHERE id = $1::uuid AND status IN ('pending', 'candidate') RETURNING id::text",
    )
    .bind(&r.id)
    .bind(&target.id)
    .fetch_optional(db)
    .await?;
    if claimed.is_none() {
        return Ok(Absorbed::NotOpen(r.id.clone()));
    }
    let release = || async {
        sqlx::query(
            "UPDATE skill_proposals
                SET status = (CASE WHEN $3 = 'pending' THEN 'pending' ELSE 'candidate' END)::skill_proposal_status, merged_into_id = NULL
              WHERE id = $1::uuid AND status = 'merged' AND merged_into_id = $2::uuid",
        )
        .bind(&r.id)
        .bind(&target.id)
        .bind(&r.status)
        .execute(db)
        .await
    };
    let refs = if r.source_refs.is_empty() {
        r.source_ref.iter().cloned().collect()
    } else {
        r.source_refs.clone()
    };
    let merged = match merge_into(state, db, target, r, &refs, allow_distinct).await {
        Ok(Fold::Done(m)) => m,
        Ok(Fold::Distinct) => {
            release().await?;
            return Ok(Absorbed::Distinct);
        }
        Ok(Fold::Refused(why)) => {
            release().await?;
            return Ok(Absorbed::Refused(why));
        }
        Ok(Fold::NotOpen) => {
            release().await?;
            return Ok(Absorbed::NotOpen(target.id.clone()));
        }
        Err(e) => {
            release().await?;
            return Err(e);
        }
    };
    // Rows merged into `row` earlier now point at `target` (one hop).
    sqlx::query(
        "UPDATE skill_proposals SET merged_into_id = $2::uuid WHERE merged_into_id = $1::uuid AND status = 'merged'",
    )
    .bind(&r.id)
    .bind(&target.id)
    .execute(db)
    .await?;
    let promoted = if r.status == "pending" && merged.status == "candidate" {
        // A shown proposal folded into one not shown yet stays in front of the owner.
        sqlx::query(
            "UPDATE skill_proposals SET status = 'pending', surfaced_at = date_trunc('milliseconds', clock_timestamp())
              WHERE id = $1::uuid AND status = 'candidate'",
        )
        .bind(&target.id)
        .execute(db)
        .await?
        .rows_affected()
            > 0
    } else {
        promote_if_eligible(state, db, &target.id).await? == Promote::Promoted
    };
    tracing::info!(proposal_id = %r.id, into = %target.id, verdict = merged.verdict,
        merge_degraded = merged.degraded, promoted, "Skill proposal absorbed into another");
    Ok(Absorbed::Merged(Merged {
        verdict: merged.verdict,
        degraded: merged.degraded,
        proposal: target.id.clone(),
        promoted,
    }))
}

/// `mergeIntoProposal`'s outcome: the verdict, whether it degraded, and
/// the target's status after the write.
pub(super) struct Folded {
    pub(super) verdict: &'static str,
    pub(super) degraded: bool,
    pub(super) status: String,
}

/// `mergeIntoProposal`'s result.
pub(super) enum Fold {
    Done(Folded),
    Distinct,
    /// No model may read the two at their protection level; why. Nothing was
    /// changed: a count-only merge would lose what the observation says.
    Refused(String),
    /// `target` is no longer open (`ProposalNotOpenError`).
    NotOpen,
}

/// `mergeIntoProposal(target, incoming, refs, { allowDistinct, exemplars })`.
#[allow(clippy::too_many_lines)] // one merge, from the model's verdict to the row
pub(super) async fn merge_into(
    state: &Arc<AppState>,
    db: &PgPool,
    target: &Row,
    incoming: &Row,
    refs: &[String],
    allow_distinct: bool,
) -> Result<Fold, Failure> {
    let carries = target.content(db).await.and(incoming.content(db).await);
    let reply =
        ask_merge_model(state, db, target, incoming, allow_distinct, carries.clone()).await?;
    if let ModelReply::Refused(why) = reply {
        tracing::info!(proposal_id = %target.id, incoming = %incoming.name, %why, "Skill proposal merge left undone");
        return Ok(Fold::Refused(why));
    }
    if reply == ModelReply::Distinct {
        tracing::info!(proposal_id = %target.id, incoming = %incoming.name, "Skill proposal merge: the model says it is a different skill");
        return Ok(Fold::Distinct);
    }
    let mut degraded: Option<&'static str> = match &reply {
        ModelReply::Merged(..)
        | ModelReply::Unchanged
        | ModelReply::Distinct
        | ModelReply::Refused(_) => None,
        ModelReply::Truncated => Some("truncated"),
        ModelReply::Malformed(_) => Some("malformed"),
        ModelReply::NoModel => Some("no_model"),
        ModelReply::ModelError => Some("model_error"),
    };
    if let Some(reason) = degraded {
        let detail = match &reply {
            ModelReply::Malformed(d) => *d,
            _ => "",
        };
        // In the related band only the model's verdict makes the two one skill.
        if allow_distinct {
            tracing::warn!(proposal_id = %target.id, incoming = %incoming.name, reason, detail,
                "Skill proposal merge: the merge model could not judge a related pair; treating them as different skills");
            return Ok(Fold::Distinct);
        }
        tracing::warn!(proposal_id = %target.id, reason, detail, "Skill proposal merge degraded to a count-only merge");
    }
    let text = match &reply {
        ModelReply::Merged(d, c) => Some((d.clone(), c.clone())),
        _ => None,
    };
    let embedding = match &text {
        Some((d, _)) => embedding_of(db, &target.name, d, &target.id, carries.clone()).await,
        None => None,
    };
    let (origins, origin_level) = crate::protection_policy::origins_of(&carries);
    let mut tx = db.begin().await?;
    let current: Option<(String, String, i32, String, Option<String>)> = sqlx::query_as(
        "SELECT status::text, draft_prompt_template, exemplar_count, source_refs::text, signal
           FROM skill_proposals WHERE id = $1::uuid LIMIT 1 FOR UPDATE",
    )
    .bind(&target.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, draft, _, current_refs, signal)) = current else {
        return Ok(Fold::NotOpen);
    };
    if !is_open(&status) {
        return Ok(Fold::NotOpen);
    }
    // Merged by someone else since the model read it: keep their text.
    let change = text.as_ref().filter(|_| draft == target.draft);
    if text.is_some() && change.is_none() {
        degraded = Some("concurrent_change");
    }
    let current_refs: Vec<String> = serde_json::from_str(&current_refs).unwrap_or_default();
    let refs = append_source_refs(&current_refs, refs);
    let signal = stronger_signal(signal.as_deref(), incoming.signal.as_deref());
    let updated: Option<String> = sqlx::query_scalar(
        "UPDATE skill_proposals SET exemplar_count = exemplar_count + $2, source_refs = $3::jsonb,
            last_exemplar_at = date_trunc('milliseconds', clock_timestamp()), signal = $4,
            previous_draft = CASE WHEN $5 THEN draft_prompt_template ELSE previous_draft END,
            description = CASE WHEN $5 THEN $6 ELSE description END,
            draft_prompt_template = CASE WHEN $5 THEN $7 ELSE draft_prompt_template END,
            embedding = CASE WHEN $5 THEN $8::vector ELSE embedding END,
            written_in = ARRAY(SELECT DISTINCT o FROM unnest(written_in || $9::uuid[]) o),
            written_level = greatest(written_level, $10::smallint)
          WHERE id = $1::uuid AND status IN ('pending', 'candidate') RETURNING status::text",
    )
    .bind(&target.id)
    .bind(incoming.exemplar_count.max(1))
    .bind(json!(refs).to_string())
    .bind(signal)
    .bind(change.is_some())
    .bind(change.map(|c| c.0.as_str()))
    .bind(change.map(|c| c.1.as_str()))
    .bind(embedding.as_ref().map(|v| json!(v).to_string()))
    .bind(origins)
    .bind(origin_level)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(status) = updated else {
        return Ok(Fold::NotOpen);
    };
    let verdict = if matches!(reply, ModelReply::Merged(..)) && degraded.is_none() {
        "merged"
    } else {
        "unchanged"
    };
    tracing::info!(proposal_id = %target.id, verdict, degraded_reason = degraded, "Merged an observation into a skill proposal");
    Ok(Fold::Done(Folded {
        verdict,
        degraded: degraded.is_some(),
        status,
    }))
}

/// `strongerSignal`: correction > recovery > procedure > none (an unknown
/// signal ranks above all, as `indexOf`'s -1 makes it in Node).
fn stronger_signal<'a>(a: Option<&'a str>, b: Option<&'a str>) -> Option<&'a str> {
    let rank = |s: Option<&str>| {
        s.map_or(0, |s| {
            SIGNALS
                .iter()
                .position(|x| *x == s)
                .map_or(SIGNALS.len() + 1, |i| SIGNALS.len() - i)
        })
    };
    if rank(a) >= rank(b) { a } else { b }
}

/// `appendSourceRefs`: newest last, at most [`MAX_SOURCE_REFS`].
fn append_source_refs(existing: &[String], added: &[String]) -> Vec<String> {
    let all: Vec<String> = existing.iter().chain(added).cloned().collect();
    all[all.len().saturating_sub(MAX_SOURCE_REFS)..].to_vec()
}

/// `embeddingOf`: the merged text's embedding, `None` without the capability
/// or when it cannot be computed (refilled by a later dedup).
async fn embedding_of(
    db: &PgPool,
    name: &str,
    description: &str,
    id: &str,
    carries: Content,
) -> Option<Vec<f64>> {
    if !super::super::knowledge::embedding_on(db)
        .await
        .unwrap_or(false)
    {
        return None;
    }
    match crate::note_embed::embed_document(&format!("{name}\n{description}"), carries).await {
        Ok(v) => Some(v),
        Err(err) => {
            tracing::warn!(%err, proposal_id = id, "Skill proposal merge: could not embed the merged text; it is embedded on the next dedup");
            None
        }
    }
}

/// `MergeReply` plus `callMergeModel`'s `no_model` / `model_error`.
#[derive(Debug, PartialEq)]
pub(super) enum ModelReply {
    Merged(String, String),
    Unchanged,
    Distinct,
    Truncated,
    Malformed(&'static str),
    NoModel,
    ModelError,
    /// [`Call::Refused`].
    Refused(String),
}

/// `askMergeModel(target, incoming, allowDistinct)`.
async fn ask_merge_model(
    state: &Arc<AppState>,
    db: &PgPool,
    target: &Row,
    incoming: &Row,
    allow_distinct: bool,
    carries: Content,
) -> Result<ModelReply, Failure> {
    let input = json!({
        "allowDistinct": allow_distinct,
        "existing": { "name": target.name, "description": target.description, "content": target.draft },
        "incoming": { "name": incoming.name, "description": incoming.description, "content": incoming.draft },
    })
    .to_string();
    let call = call_merge_model(
        state,
        db,
        MERGE_PROMPT,
        input,
        &target.user_id,
        target.workspace_id.as_deref(),
        "skill-proposal-merge",
        &target.id,
        carries,
    )
    .await?;
    Ok(match call {
        Call::Reply(content, finish) => interpret(&content, &finish, allow_distinct),
        Call::NoModel => ModelReply::NoModel,
        Call::Refused(why) => ModelReply::Refused(why),
        Call::Unusable(_) | Call::ModelError => ModelReply::ModelError,
    })
}

/// `MergeModelCall`.
pub(super) enum Call {
    Reply(String, String),
    NoModel,
    /// The workspace sets a model that cannot be used; why.
    Unusable(String),
    /// No model may read these texts at their protection level; why. Others
    /// may still be read.
    Refused(String),
    ModelError,
}

/// `callMergeModel(prompt, input, ctx)` on the `background` topic, of
/// `workspace` when the texts belong to one.
#[allow(clippy::too_many_arguments)] // one call's whole shape
pub(super) async fn call_merge_model(
    state: &Arc<AppState>,
    db: &PgPool,
    prompt: &str,
    input: String,
    user: &str,
    workspace: Option<&str>,
    request_type: &str,
    log_id: &str,
    carries: Content,
) -> Result<Call, Failure> {
    let system = format!("{}\n\n{prompt}", octipus_agent::prompt::SECURITY_PREAMBLE);
    call_background(
        state,
        db,
        system,
        input,
        user,
        workspace,
        request_type,
        log_id,
        (0.0, None),
        carries,
    )
    .await
}

/// One JSON-mode call on the `background` topic's model: `(temperature,
/// output cap)` in `sampling`, the cap bounded by the row's own. A local model
/// answers where the level of `carries` keeps the texts from the bound one.
#[allow(clippy::too_many_arguments)] // one call's whole shape
pub(super) async fn call_background(
    state: &Arc<AppState>,
    db: &PgPool,
    system: String,
    input: String,
    user: &str,
    workspace: Option<&str>,
    request_type: &str,
    log_id: &str,
    sampling: (f64, Option<i64>),
    carries: Content,
) -> Result<Call, Failure> {
    let model = match background_model(db, user, workspace).await {
        Ok(Some(model)) => model,
        Ok(None) => return Ok(Call::NoModel),
        Err(ResolveError::Workspace(why)) => {
            tracing::warn!(%why, id = log_id, request_type, "Merge model call failed");
            return Ok(Call::Unusable(why));
        }
        Err(ResolveError::Db(err)) => return Err(err.into()),
    };
    let level = crate::protection_policy::level_of(db, &carries).await;
    let (model, provider) = match KeyedProvider::for_job(state, model, carries.clone(), user).await
    {
        Ok(job) => job,
        Err(why) => {
            tracing::warn!(%why, id = log_id, request_type, "Merge model call refused");
            return Ok(Call::Refused(why));
        }
    };
    Ok(
        match complete(
            &provider,
            db,
            &model,
            system,
            input,
            user,
            workspace,
            request_type,
            sampling,
        )
        .await
        {
            Ok((content, finish)) => Call::Reply(content, finish),
            Err(err) => {
                tracing::warn!(%err, id = log_id, model = %model.model_id, request_type, "Merge model call failed");
                // A conversation of theirs rose since the model was chosen.
                if crate::protection_policy::level_of(db, &carries).await > level {
                    Call::Refused(err)
                } else {
                    Call::ModelError
                }
            }
        },
    )
}

/// `callMergeModel`: one JSON-mode call, its usage logged for `workspace`.
#[allow(clippy::too_many_arguments)] // one call's whole shape
async fn complete(
    provider: &KeyedProvider,
    db: &PgPool,
    row: &ModelConfigRow,
    system: String,
    input: String,
    user: &str,
    workspace: Option<&str>,
    request_type: &str,
    (temperature, cap): (f64, Option<i64>),
) -> Result<(String, String), String> {
    let max = row
        .default_max_tokens
        .map_or(DEFAULT_MAX_OUTPUT_TOKENS, i64::from)
        .min(i64::from(row.max_tokens))
        .min(cap.unwrap_or(i64::MAX));
    let req = Request {
        model: row.model_id.clone(),
        messages: vec![Message::system(system), Message::user(input)],
        temperature: Some(temperature),
        max_tokens: u32::try_from(max.max(0)).ok(),
        response_format: Some(json!({ "type": "json_object" })),
        user_id: Some(user.to_owned()),
        ..Request::default()
    };
    let done = provider.complete(&req).await.map_err(|e| e.message)?;
    log_job_usage(db, row, &done.usage, user, workspace, request_type).await;
    Ok((done.content, done.finish_reason))
}

/// `readMergeJson`: the reply's JSON object, else why there is none.
pub(super) fn read_json(raw: &str, finish: &str) -> Result<Map<String, Value>, ModelReply> {
    if finish == "length" {
        return Err(ModelReply::Truncated);
    }
    let (Some(start), Some(end)) = (raw.find('{'), raw.rfind('}')) else {
        return Err(ModelReply::Malformed("no JSON object in the response"));
    };
    if end <= start {
        return Err(ModelReply::Malformed("no JSON object in the response"));
    }
    match serde_json::from_str::<Value>(&raw[start..=end]) {
        Ok(Value::Object(m)) => Ok(m),
        // A parse that yields a non-object fails the schema in Node.
        Ok(_) => Err(ModelReply::Malformed("")),
        Err(_) => Err(ModelReply::Malformed("invalid JSON")),
    }
}

/// `interpretMergeReply(raw, finishReason, allowDistinct)` over `readMergeJson`.
fn interpret(raw: &str, finish: &str, allow_distinct: bool) -> ModelReply {
    const SCHEMA: &str = "verdict, description and content are required";
    let m = match read_json(raw, finish) {
        Ok(m) => m,
        Err(ModelReply::Malformed("")) => return ModelReply::Malformed(SCHEMA),
        Err(r) => return r,
    };
    let (Some(verdict), Some(Value::String(d)), Some(Value::String(c))) = (
        m.get("verdict").and_then(Value::as_str),
        m.get("description"),
        m.get("content"),
    ) else {
        return ModelReply::Malformed(SCHEMA);
    };
    match verdict {
        // Without allowDistinct, `distinct` reads as `unchanged`.
        "distinct" if allow_distinct => ModelReply::Distinct,
        "distinct" | "unchanged" => ModelReply::Unchanged,
        "merged" => {
            let pii = |s: &str| octipus_memory::pii::filter_pii(js_trim(s)).0;
            let description = pii(d);
            let content = pii(c);
            let content =
                &content[..octipus_models::js::utf16_to_byte(&content, MAX_MERGED_CONTENT_CHARS)];
            if description.is_empty() || content.is_empty() {
                return ModelReply::Malformed("a merged reply needs a description and content");
            }
            ModelReply::Merged(description, content.to_owned())
        }
        _ => ModelReply::Malformed(SCHEMA),
    }
}

/// `learning.<key>` of the install's settings, else Node's default.
pub(super) async fn learning(state: &AppState, key: &str, default: f64) -> f64 {
    let settings = match &state.native {
        Some(n) => n.settings().current().await,
        None => None,
    };
    settings
        .and_then(|s| {
            s.service
                .get(&format!("learning.{key}"))
                .and_then(Value::as_f64)
        })
        .unwrap_or(default)
}

/// `PromoteResult`: promoted, or why not.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Promote {
    Promoted,
    Not(&'static str),
}

/// `promoteIfEligible`: the candidate surfaces when it recurred (or rests on
/// a correction) and neither surfacing cap is reached.
pub(super) async fn promote_if_eligible(
    state: &AppState,
    db: &PgPool,
    id: &str,
) -> Result<Promote, sqlx::Error> {
    let found: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT status::text, user_id::text, source_refs::text, signal FROM skill_proposals WHERE id = $1::uuid LIMIT 1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some((status, user, refs, signal)) = found else {
        return Ok(Promote::Not("not_found"));
    };
    if status != "candidate" {
        return Ok(Promote::Not("not_candidate"));
    }
    let refs: Value = serde_json::from_str(&refs).unwrap_or_else(|_| json!([]));
    if !is_recurring(
        &refs,
        signal.as_deref(),
        learning(state, "recurrenceSessions", 2.0).await,
    ) {
        return Ok(Promote::Not("not_recurring"));
    }
    let (pending, today): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE status = 'pending'),
                count(*) FILTER (WHERE source_ref LIKE 'learning:%' AND surfaced_at >= now() - interval '24 hours')
           FROM skill_proposals WHERE user_id = $1::uuid AND kind <> 'patch'",
    )
    .bind(&user)
    .fetch_one(db)
    .await?;
    #[allow(clippy::cast_precision_loss)]
    let cap = if pending as f64 >= learning(state, "maxPendingSkillProposals", 10.0).await {
        Some("max_pending")
    } else if today as f64 >= learning(state, "maxSkillProposalsPerDay", 2.0).await {
        Some("per_day")
    } else {
        None
    };
    if let Some(cap) = cap {
        tracing::info!(proposal_id = id, user_id = %user, cap, "Skill proposal stays a candidate: surfacing cap reached");
        return Ok(Promote::Not(cap));
    }
    let surfaced = sqlx::query(
        "UPDATE skill_proposals SET status = 'pending', surfaced_at = date_trunc('milliseconds', clock_timestamp())
          WHERE id = $1::uuid AND status = 'candidate'",
    )
    .bind(id)
    .execute(db)
    .await?
    .rows_affected()
        > 0;
    if !surfaced {
        return Ok(Promote::Not("not_candidate"));
    }
    tracing::info!(proposal_id = id, user_id = %user, "Skill proposal surfaced");
    Ok(Promote::Promoted)
}

/// `candidateIsRecurring`.
pub(super) fn is_recurring(refs: &Value, signal: Option<&str>, recurrence_sessions: f64) -> bool {
    #[allow(clippy::cast_precision_loss)]
    let sessions = session_count(refs) as f64;
    signal == Some("correction") || sessions >= recurrence_sessions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_reply_and_helpers_follow_node() {
        assert_eq!(interpret("{}", "length", false), ModelReply::Truncated);
        assert_eq!(
            interpret("no json", "stop", false),
            ModelReply::Malformed("no JSON object in the response")
        );
        assert_eq!(
            interpret("} {", "stop", false),
            ModelReply::Malformed("no JSON object in the response")
        );
        assert_eq!(
            interpret("{oops}", "stop", false),
            ModelReply::Malformed("invalid JSON")
        );
        assert_eq!(
            interpret(r#"{"verdict":"merged"}"#, "stop", false),
            ModelReply::Malformed("verdict, description and content are required")
        );
        let distinct = r#"x {"verdict":"distinct","description":"","content":""} y"#;
        assert_eq!(interpret(distinct, "stop", false), ModelReply::Unchanged);
        assert_eq!(interpret(distinct, "stop", true), ModelReply::Distinct);
        assert_eq!(
            interpret(
                r#"{"verdict":"merged","description":"  ","content":"x"}"#,
                "stop",
                false
            ),
            ModelReply::Malformed("a merged reply needs a description and content")
        );
        let long = "é".repeat(9000);
        let merged = interpret(
            &json!({ "verdict": "merged", "description": " One. ", "content": long }).to_string(),
            "stop",
            false,
        );
        let ModelReply::Merged(d, c) = merged else {
            panic!("{merged:?}")
        };
        assert_eq!((d.as_str(), c.chars().count()), ("One.", 8000));

        assert_eq!(
            stronger_signal(Some("procedure"), Some("correction")),
            Some("correction")
        );
        assert_eq!(stronger_signal(Some("recovery"), None), Some("recovery"));
        assert_eq!(stronger_signal(None, None), None);
        assert_eq!(
            stronger_signal(Some("odd"), Some("correction")),
            Some("odd")
        );
        let refs: Vec<String> = (0..48).map(|i| i.to_string()).collect();
        let added = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let out = append_source_refs(&refs, &added);
        assert_eq!(
            (out.len(), out[0].as_str(), out[49].as_str()),
            (50, "1", "c")
        );
    }
}
