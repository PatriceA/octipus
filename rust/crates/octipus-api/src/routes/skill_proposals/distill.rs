//! The `distill_skill` path (src/tools/skill-distill/{distill,distiller,dedup,
//! trajectory-source}.ts, src/services/file-skill-proposal.ts): one JSON-mode
//! call to the `background` lane's model distils a reusable skill from
//! material; the skill is filed as the user's own request (origin `manual`):
//! pending at once, exempt from the caps, dropped when a live skill or a
//! still-suppressed rejection covers it, merged into an open proposal it
//! duplicates (the merge model of [`super::merge`]), else inserted.
//!
//! Not ported: filing with origin `learning` (candidates, signals, the
//! surfacing caps) and `extendsProposalId`, which only the automatic learning
//! check uses; patch proposals.

use std::sync::Arc;

use octipus_models::content::Content;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use super::consolidate::{ensure_proposal_embeddings, ensure_skill_embeddings};
use super::merge::{
    Call, Fold, ROW_SQL, Row, RowTuple, call_background, learning, merge_into, row,
};
use super::{normalize_skill_name, session_count};
use crate::AppState;
use crate::pipeline::Failure;

pub(crate) const PROMPT: &str = r#"You distill a REUSABLE skill from the material a user provides (a conversation, a document, or notes).

Extract the general *procedure* — the repeatable how-to — NOT the specific instance. Strip names, IDs, and one-off details; keep the steps, principles, and gotchas that would help next time.

Respond with ONLY a JSON object, no prose, no code fence:
{
  "name": "<short kebab-case-ish title, 2-5 words>",
  "description": "<one sentence: what this skill is for>",
  "content": "<the reusable procedure in markdown: numbered steps and/or principles>"
}

If the material contains nothing worth saving as a reusable skill, respond with exactly: {"name":"","description":"","content":""}"#;

/// `DistilledSkill`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Skill {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) content: String,
}

/// `DistillOutcome`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Skill(Skill),
    None,
    Truncated,
    Malformed(&'static str),
}

/// `extractJsonObject`: a fenced object, else the outermost braces.
fn extract_json_object(raw: &str) -> Option<&str> {
    let fenced = Regex::new(r"(?is)```(?:json)?\s*(\{.*?\})\s*```").ok()?;
    if let Some(c) = fenced.captures(raw) {
        return c.get(1).map(|m| m.as_str());
    }
    let (start, end) = (raw.find('{')?, raw.rfind('}')?);
    (end > start).then(|| &raw[start..=end])
}

/// `interpretDistillOutput(raw, finishReason)`.
pub(crate) fn interpret(raw: &str, finish: &str) -> Outcome {
    if finish == "length" {
        return Outcome::Truncated;
    }
    let Some(text) = extract_json_object(raw) else {
        return Outcome::Malformed("no JSON object in the response");
    };
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return Outcome::Malformed("invalid JSON");
    };
    let Some(obj) = parsed.as_object() else {
        return Outcome::Malformed("response is not a JSON object");
    };
    let field = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(|s| octipus_models::js::trim(s).to_owned())
    };
    let (Some(name), Some(description), Some(content)) =
        (field("name"), field("description"), field("content"))
    else {
        return Outcome::Malformed("name, description and content must all be strings");
    };
    match (name.is_empty(), description.is_empty(), content.is_empty()) {
        (true, true, true) => Outcome::None,
        (false, false, false) => Outcome::Skill(Skill {
            name,
            description,
            content,
        }),
        _ => Outcome::Malformed("some but not all required fields are blank"),
    }
}

/// `skillFingerprint(userId, name)`.
pub(crate) fn fingerprint(user: &str, name: &str) -> String {
    let normalized = normalize_skill_name(name);
    let key = if normalized.is_empty() {
        octipus_models::js::trim(name).to_lowercase()
    } else {
        normalized
    };
    Sha256::digest(format!("{user}:{key}"))
        .iter()
        .fold(String::new(), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// What filing a distilled skill does (`DedupDecision`).
enum Decision {
    Skill {
        id: String,
        name: String,
    },
    Suppressed {
        name: String,
        until: String,
    },
    Merge {
        target: Box<Row>,
        allow_distinct: bool,
    },
    Insert {
        embedding: Option<Vec<f64>>,
    },
}

fn vector(v: &[f64]) -> String {
    json!(v).to_string()
}

/// A proposal row of `user` by id.
async fn proposal(db: &PgPool, id: &str) -> Result<Option<Row>, Failure> {
    let t: Option<RowTuple> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ROW_SQL} WHERE id = $1::uuid"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(t.map(row))
}

/// Step 1 on one row: open → merge, still-suppressed rejection → drop.
async fn by_row(db: &PgPool, r: Row) -> Result<Option<Decision>, Failure> {
    if matches!(r.status.as_str(), "pending" | "candidate") {
        return Ok(Some(Decision::Merge {
            target: Box::new(r),
            allow_distinct: false,
        }));
    }
    if r.status == "rejected" {
        let until: Option<String> = sqlx::query_scalar(
            "SELECT to_char(rejected_until AT TIME ZONE 'UTC', 'YYYY-MM-DD') FROM skill_proposals
              WHERE id = $1::uuid AND rejected_until > now()",
        )
        .bind(&r.id)
        .fetch_optional(db)
        .await?
        .flatten();
        if let Some(until) = until {
            return Ok(Some(Decision::Suppressed {
                name: r.name,
                until,
            }));
        }
    }
    Ok(None)
}

/// `decideSkillProposal` for origin `manual` without `extendsProposalId`, for a
/// skill of `place` (a workspace, or everything). What applies to everything
/// covers it too; only proposals for the same place are merged.
#[allow(clippy::too_many_lines)] // the dedup ladder, step for step
async fn decide(
    state: &AppState,
    db: &PgPool,
    (user, place): (&str, Option<&str>),
    fp: &str,
    skill: &Skill,
    carries: &Content,
) -> Result<Decision, Failure> {
    let duplicate = learning(state, "duplicateSimilarity", 0.85).await;
    let related = learning(state, "relatedSimilarity", 0.70).await;
    // 1. Same normalized name, same user; a merged row is followed once.
    let latest: Option<RowTuple> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ROW_SQL} WHERE fingerprint = $1 AND user_id = $2::uuid
            AND (workspace_id IS NOT DISTINCT FROM $3::uuid
                 OR (workspace_id IS NULL AND status = 'rejected' AND rejected_until > now()))
          ORDER BY created_at DESC LIMIT 1"
    )))
    .bind(fp)
    .bind(user)
    .bind(place)
    .fetch_optional(db)
    .await?;
    if let Some(t) = latest {
        let latest = row(t);
        let merged_into: Option<String> = if latest.status == "merged" {
            sqlx::query_scalar(
                "SELECT merged_into_id::text FROM skill_proposals WHERE id = $1::uuid",
            )
            .bind(&latest.id)
            .fetch_one(db)
            .await?
        } else {
            None
        };
        let mut decision = by_row(db, latest).await?;
        if decision.is_none()
            && let Some(id) = merged_into
            && let Some(into) = proposal(db, &id).await?.filter(|p| p.user_id == user)
        {
            decision = by_row(db, into).await?;
        }
        if let Some(d) = decision {
            return Ok(d);
        }
    }
    // 2a. The same normalized name as a live skill (not for a name that
    // normalizes to nothing, which would match every other such name).
    let normalized = normalize_skill_name(&skill.name);
    if !normalized.is_empty() {
        let named: Option<(String, String)> = sqlx::query_as(
            "SELECT id, name FROM skills
              WHERE (user_id::text = $1 OR is_system) AND archived_at IS NULL
                AND (workspace_id IS NULL OR workspace_id = $3::uuid)
                AND trim(both '-' from lower(regexp_replace(name, '[^a-zA-Z0-9]+', '-', 'g'))) = $2
              LIMIT 1",
        )
        .bind(user)
        .bind(&normalized)
        .bind(place)
        .fetch_optional(db)
        .await?;
        if let Some((id, name)) = named {
            return Ok(Decision::Skill { id, name });
        }
    }
    let embedding = incoming_embedding(db, user, skill, carries.clone()).await;
    if let Some(e) = &embedding {
        let (v, dims) = (vector(e), i32::try_from(e.len()).unwrap_or(0));
        // 2b. Semantically the same as a live skill.
        let near: Option<(String, String, f64)> = sqlx::query_as(
            "SELECT id, name, 1 - (description_embedding <=> $2::vector) FROM skills
              WHERE (user_id::text = $1 OR is_system) AND archived_at IS NULL
                AND (workspace_id IS NULL OR workspace_id = $4::uuid)
                AND description_embedding IS NOT NULL AND vector_dims(description_embedding) = $3
              ORDER BY description_embedding <=> $2::vector LIMIT 1",
        )
        .bind(user)
        .bind(&v)
        .bind(dims)
        .bind(place)
        .fetch_optional(db)
        .await?;
        if let Some((id, name, similarity)) = near
            && similarity >= duplicate
        {
            return Ok(Decision::Skill { id, name });
        }
        // 3. The user's other proposals (a patch's draft is not a new skill).
        let nearest = |open: bool| {
            let filter = if open {
                "status IN ('pending', 'candidate') AND workspace_id IS NOT DISTINCT FROM $4::uuid"
            } else {
                "status = 'rejected' AND rejected_until > now()
                    AND (workspace_id IS NULL OR workspace_id = $4::uuid)"
            };
            sqlx::query_as::<_, (String, f64)>(sqlx::AssertSqlSafe(format!(
                "SELECT id::text, 1 - (embedding <=> $2::vector) FROM skill_proposals
                  WHERE user_id = $1::uuid AND kind <> 'patch' AND {filter}
                    AND embedding IS NOT NULL AND vector_dims(embedding) = $3
                  ORDER BY embedding <=> $2::vector LIMIT 1"
            )))
            .bind(user.to_owned())
            .bind(v.clone())
            .bind(dims)
            .bind(place.map(str::to_owned))
        };
        if let Some((id, similarity)) = nearest(false).fetch_optional(db).await?
            && similarity >= duplicate
            && let Some(r) = proposal(db, &id).await?
            && let Some(Decision::Suppressed { name, until }) = by_row(db, r).await?
        {
            return Ok(Decision::Suppressed { name, until });
        }
        if let Some((id, similarity)) = nearest(true).fetch_optional(db).await?
            && similarity >= related
            && let Some(target) = proposal(db, &id).await?
            && matches!(target.status.as_str(), "pending" | "candidate")
        {
            return Ok(Decision::Merge {
                target: Box::new(target),
                allow_distinct: similarity < duplicate,
            });
        }
    }
    Ok(Decision::Insert { embedding })
}

/// The incoming skill's embedding after bringing the stored ones up to date;
/// `None` without an embedding model (the name checks still work).
async fn incoming_embedding(
    db: &PgPool,
    user: &str,
    skill: &Skill,
    carries: Content,
) -> Option<Vec<f64>> {
    if !super::super::knowledge::embedding_on(db)
        .await
        .unwrap_or(false)
    {
        return None;
    }
    let _ = ensure_skill_embeddings(db).await;
    let _ = ensure_proposal_embeddings(db, user).await;
    match crate::note_embed::embed_document(
        &format!("{}\n{}", skill.name, skill.description),
        carries,
    )
    .await
    {
        Ok(v) => Some(v),
        Err(err) => {
            tracing::warn!(%err, user_id = user, "Skill dedup: no embedding available — name checks only");
            None
        }
    }
}

/// `fileSkillProposal(distilled, userId, sourceRef)` with origin `manual`.
async fn file(
    state: &Arc<AppState>,
    db: &PgPool,
    skill: &Skill,
    (user, place): (&str, Option<&str>),
    source_ref: &str,
    carries: &Content,
) -> Result<Value, Failure> {
    let fp = fingerprint(user, &skill.name);
    for attempt in 1..=2 {
        let embedding = match decide(state, db, (user, place), &fp, skill, carries).await? {
            Decision::Skill { id, name } => {
                return Ok(json!({
                    "distilled": false, "deduped": true, "existingSkillId": id, "name": name,
                    "message": format!("Already covered by the existing skill \"{name}\" — nothing filed. Edit that skill if it needs updating."),
                }));
            }
            Decision::Suppressed { name, until } => {
                return Ok(json!({
                    "distilled": false, "deduped": true, "name": name,
                    "message": format!("\"{name}\" was rejected and stays suppressed until {until} — nothing filed."),
                }));
            }
            Decision::Merge {
                target,
                allow_distinct,
            } => {
                let incoming = Row {
                    id: String::new(),
                    user_id: user.to_owned(),
                    workspace_id: place.map(str::to_owned),
                    status: "pending".into(),
                    kind: "skill".into(),
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    draft: skill.content.clone(),
                    signal: None,
                    source_refs: vec![source_ref.to_owned()],
                    source_ref: Some(source_ref.to_owned()),
                    exemplar_count: 1,
                    learned: Some(carries.clone()),
                };
                match merge_into(
                    state,
                    db,
                    &target,
                    &incoming,
                    &incoming.source_refs,
                    allow_distinct,
                )
                .await?
                {
                    Fold::Done(f) => return described_merge(state, db, &target.id, &f).await,
                    Fold::NotOpen if attempt > 1 => {
                        return Err(Failure::internal("Skill proposal is no longer open"));
                    }
                    // Resolved meanwhile: deciding again sees its new state.
                    Fold::NotOpen => continue,
                    // One no model may compare is kept as a proposal of its own.
                    Fold::Distinct | Fold::Refused(_) => {
                        incoming_embedding(db, user, skill, carries.clone()).await
                    }
                }
            }
            Decision::Insert { embedding } => embedding,
        };
        return insert(
            db,
            skill,
            (user, place),
            source_ref,
            &fp,
            embedding.as_deref(),
            carries,
        )
        .await;
    }
    Err(Failure::internal("Skill proposal is no longer open"))
}

async fn insert(
    db: &PgPool,
    skill: &Skill,
    (user, place): (&str, Option<&str>),
    source_ref: &str,
    fp: &str,
    embedding: Option<&[f64]>,
    carries: &Content,
) -> Result<Value, Failure> {
    let (origins, origin_level) = crate::protection_policy::origins_of(carries);
    let id: String = sqlx::query_scalar(
        "INSERT INTO skill_proposals (user_id, fingerprint, name, description, draft_prompt_template, kind, status,
           source_ref, source_refs, exemplar_count, embedding, surfaced_at, last_exemplar_at,
           written_in, written_level, workspace_id)
         VALUES ($1::uuid, $2, $3, $4, $5, 'skill', 'pending', $6, $7::jsonb, 1, $8::vector,
                 date_trunc('milliseconds', clock_timestamp()), date_trunc('milliseconds', clock_timestamp()),
                 $9::uuid[], $10, $11::uuid)
         RETURNING id::text",
    )
    .bind(user)
    .bind(fp)
    .bind(&skill.name)
    .bind(&skill.description)
    .bind(&skill.content)
    .bind(source_ref)
    .bind(json!([source_ref]).to_string())
    .bind(embedding.map(vector))
    .bind(origins)
    .bind(origin_level)
    .bind(place)
    .fetch_one(db)
    .await?;
    tracing::info!(proposal_id = %id, name = %skill.name, user_id = user, "Distilled a skill proposal");
    Ok(json!({
        "distilled": true, "proposalId": id, "name": skill.name, "description": skill.description,
        "status": "pending",
        "note": "Filed as a pending skill proposal for review (not yet a live skill).",
    }))
}

/// `describeMerge` for origin `manual`: a candidate is shown at once.
async fn described_merge(
    state: &Arc<AppState>,
    db: &PgPool,
    id: &str,
    f: &super::merge::Folded,
) -> Result<Value, Failure> {
    let _ = state;
    let mut surfaced = false;
    if f.status == "candidate" {
        surfaced = sqlx::query(
            "UPDATE skill_proposals SET status = 'pending', surfaced_at = date_trunc('milliseconds', clock_timestamp())
              WHERE id = $1::uuid AND status = 'candidate'",
        )
        .bind(id)
        .execute(db)
        .await?
        .rows_affected()
            > 0;
    }
    let (name, status, count, refs): (String, String, i32, String) = sqlx::query_as(
        "SELECT name, status::text, exemplar_count, source_refs::text FROM skill_proposals WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    let refs: Value = serde_json::from_str(&refs).unwrap_or_else(|_| json!([]));
    let status = if status == "candidate" {
        "candidate"
    } else {
        "pending"
    };
    let seen = format!("seen {count}× in {} session(s)", session_count(&refs));
    let text = if f.verdict == "merged" {
        "its draft now includes this"
    } else {
        "its draft already covered this"
    };
    let tail = if f.degraded {
        "the merge model was unavailable, so only the count changed.".to_owned()
    } else {
        format!("{text}.")
    };
    let mut out = json!({
        "distilled": true, "deduped": true, "merged": true, "proposalId": id, "name": name, "status": status,
        "message": format!(
            "Merged into the {status} proposal \"{name}\" ({seen}); {tail}{}",
            if surfaced { " It is now shown for review." } else { "" }
        ),
    });
    if f.degraded {
        out["mergeDegraded"] = true.into();
    }
    Ok(out)
}

/// `distillToProposal(material, sourceRef, userId)`, for the workspace of the
/// conversation. `name`: the one the skill must get, instead of the model's.
/// `carries`: the material, besides what `source_ref` names.
///
/// # Errors
/// A database failure.
pub(crate) async fn distill_to_proposal(
    state: &Arc<AppState>,
    (material, source_ref): (&str, &str),
    name: Option<&str>,
    user: &str,
    workspace: Option<&str>,
    carries: Content,
) -> Result<Value, Failure> {
    let db = state.db()?;
    let carries = carries.and(super::refs_content(db, &[source_ref.to_owned()]).await);
    // 'skill_distillation' canonicalizes to the shared `background` lane.
    let call = call_background(
        state,
        db,
        PROMPT.to_owned(),
        material.to_owned(),
        user,
        workspace,
        "skill-distill",
        source_ref,
        // A full procedure in markdown, JSON-escaped, overran 1500 tokens.
        (0.2, Some(6000)),
        carries.clone(),
    )
    .await?;
    let (content, finish) = match call {
        Call::NoModel => {
            return Ok(
                json!({ "error": "No model is bound to the background lane — bind one on the Topics page.", "code": "no_model" }),
            );
        }
        Call::Unusable(why) | Call::Refused(why) => {
            return Ok(json!({ "error": why, "code": "model_unavailable" }));
        }
        // A result, not an error: nothing was written, so the outcome is
        // known and the recovery journal has nothing to ask the person.
        Call::ModelError => {
            return Ok(json!({
                "error": "The background model did not answer — no proposal filed. Try again, or check the model bound to the background lane on the Topics page.",
                "code": "model_error",
            }));
        }
        Call::Reply(c, f) => (c, f),
    };
    match interpret(&content, &finish) {
        Outcome::Truncated => Ok(json!({
            "error": "Distiller output was truncated at the token limit (finishReason=length) — no proposal filed. Retry with shorter source material.",
            "code": "truncated",
        })),
        Outcome::Malformed(reason) => Ok(json!({
            "error": format!("Distiller returned a malformed response ({reason}) — no proposal filed."),
            "code": "malformed",
        })),
        Outcome::None => Ok(
            json!({ "distilled": false, "message": "Nothing worth distilling into a reusable skill." }),
        ),
        Outcome::Skill(mut skill) => {
            if let Some(name) = name {
                name.clone_into(&mut skill.name);
            }
            let place = super::place_of(db, user, workspace).await?;
            let to = (user, place.as_deref());
            file(state, db, &skill, to, source_ref, &carries).await
        }
    }
}

/// `trajectoryToDistillMaterial(record)`.
pub(crate) fn trajectory_material(record: &Value) -> String {
    let uniq = |kind: &str, field: &str| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for s in record["steps"].as_array().into_iter().flatten() {
            if s["kind"] == kind
                && let Some(v) = s[field].as_str().filter(|v| !v.is_empty())
                && !out.iter().any(|o| o == v)
            {
                out.push(v.to_owned());
            }
        }
        out
    };
    let (tools, roles) = (uniq("tool_call", "tool"), uniq("spawn", "role"));
    let mut lines = vec![
        octipus_models::js::trim(&format!(
            "Task: {}",
            record["userMessage"].as_str().unwrap_or_default()
        ))
        .to_owned(),
        record["classification"]["topic"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map(|t| format!("Topic: {t}"))
            .unwrap_or_default(),
        if tools.is_empty() {
            String::new()
        } else {
            format!("Tools used: {}", tools.join(", "))
        },
        if roles.is_empty() {
            String::new()
        } else {
            format!("Roles involved: {}", roles.join(", "))
        },
        String::new(),
        octipus_models::js::trim(&format!(
            "Result:\n{}",
            record["finalResponse"].as_str().unwrap_or_default()
        ))
        .to_owned(),
    ];
    lines.retain(|l| !l.is_empty());
    octipus_models::js::trim(&lines.join("\n")).to_owned()
}

/// `readTrajectoryRecordLine(path, line)`: the file, else its gzip.
pub(crate) fn read_trajectory_line(path: &str, line: usize) -> Option<Value> {
    use std::io::Read as _;
    let body = if let Ok(b) = std::fs::read_to_string(path) {
        b
    } else {
        let bytes = std::fs::read(format!("{path}.gz")).ok()?;
        let mut text = String::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .read_to_string(&mut text)
            .ok()?;
        text
    };
    let raw = octipus_models::js::trim(body.split('\n').nth(line)?);
    if raw.is_empty() {
        return None;
    }
    serde_json::from_str(raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distiller_reply_is_classified_like_node() {
        let ok = r#"```json
{"name":" Rotate Token ","description":"d","content":"1. x"}
```"#;
        assert_eq!(
            interpret(ok, "stop"),
            Outcome::Skill(Skill {
                name: "Rotate Token".into(),
                description: "d".into(),
                content: "1. x".into()
            })
        );
        assert_eq!(
            interpret(r#"{"name":"","description":"","content":""}"#, "stop"),
            Outcome::None
        );
        assert_eq!(interpret("{}", "length"), Outcome::Truncated);
        assert!(matches!(interpret("nope", "stop"), Outcome::Malformed(_)));
        assert!(matches!(
            interpret(r#"{"name":"a","description":"","content":"c"}"#, "stop"),
            Outcome::Malformed(_)
        ));
        assert_eq!(
            fingerprint("u", "Token  Rotation!"),
            fingerprint("u", "token-rotation")
        );
        assert_ne!(fingerprint("u", "---"), fingerprint("u", "!!!"));
    }

    #[test]
    fn trajectory_becomes_material() {
        let r = json!({
            "userMessage": "do x", "classification": { "topic": "ops" }, "finalResponse": "done",
            "steps": [{ "kind": "tool_call", "tool": "git" }, { "kind": "tool_call", "tool": "git" }, { "kind": "spawn", "role": "coder" }],
        });
        assert_eq!(
            trajectory_material(&r),
            "Task: do x\nTopic: ops\nTools used: git\nRoles involved: coder\nResult:\ndone"
        );
    }
}
