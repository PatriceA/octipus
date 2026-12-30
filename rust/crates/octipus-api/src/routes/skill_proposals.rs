//! Distilled-skill proposals: list, approve (promote) and reject, the part
//! of src/services/skill-proposal-service.ts the gateway's `/proposals`
//! command uses (with src/skills/patch.ts for patch proposals).
//!
//! The promotion inserts or merges the skill and flips the proposal in one
//! transaction, so a failure never leaves a skill with its proposal still
//! open (re-approvable into a duplicate).

use std::collections::HashSet;
use std::sync::Arc;

use super::DecodedParam;
use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use octipus_models::content::Content;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgPool};

use octipus_rag::workspace_rule;

use super::notes::{body_object, opt_str, rows};
use super::skill_registry::is_external;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

pub(crate) mod consolidate;
pub(crate) mod distill;
mod merge;
pub(crate) use consolidate::{consolidate, consolidate_route};
pub(crate) use merge::merge_route;

/// 90 days: how long a rejected proposal stays suppressed.
const REJECT_SUPPRESSION_DAYS: i64 = 90;

/// One pending proposal as the command lists it.
pub(crate) struct Proposal {
    pub id: String,
    pub name: String,
    pub description: String,
    pub kind: String,
    pub exemplar_count: i32,
    pub patch_old_text: Option<String>,
    pub patch_new_text: Option<String>,
}

/// Why an approval was not applied (`ProposalRefusedError`: code and
/// message), or a failure.
pub(crate) enum ApproveError {
    Refused(&'static str, String),
    Db(sqlx::Error),
}

/// `ApproveOptions` beyond the owner filter: the name and prompt overrides
/// and who approves.
#[derive(Default)]
pub(crate) struct ApproveOptions<'a> {
    pub name: Option<&'a str>,
    pub system_prompt: Option<&'a str>,
    pub actor: Option<&'a str>,
    /// Where the skill applies: absent as proposed, `Some(None)` to
    /// everything, else to that workspace of the owner.
    #[allow(clippy::option_option)] // absent, null or an id
    pub workspace: Option<Option<&'a str>>,
}

/// The workspace a skill learned in `ws` is proposed for: `user`'s own
/// personal one, else none (a shared space, no workspace).
pub(crate) async fn place_of(
    db: &PgPool,
    user: &str,
    ws: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id::text FROM workspaces
          WHERE id::text = $1 AND user_id::text = $2 AND kind = 'personal'",
    )
    .bind(ws)
    .bind(user)
    .fetch_optional(db)
    .await
}

/// `ApproveResult`: the skill written and its whole row (`record`, Drizzle's
/// `.returning()` before the embedding).
pub(crate) struct Approved {
    pub id: String,
    pub name: String,
    pub record: String,
}

impl From<sqlx::Error> for ApproveError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// `listPendingProposals(user, { order: 'surfaced' })`: oldest shown first,
/// so a row number names the row the user read. Those of the workspace `ws`
/// and of none.
pub(crate) async fn list_pending(
    db: &PgPool,
    user: &str,
    ws: Option<&str>,
) -> Result<Vec<Proposal>, sqlx::Error> {
    type Row = (
        String,
        String,
        String,
        String,
        i32,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT id::text, name, description, kind::text, exemplar_count, patch_old_text, patch_new_text
           FROM skill_proposals WHERE status = 'pending' AND user_id = $1::uuid AND {}
          ORDER BY (status = 'candidate'), coalesce(surfaced_at, created_at) ASC, created_at ASC, id ASC",
        workspace_rule("workspace_id", "$2")
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, name, description, kind, exemplar_count, patch_old_text, patch_new_text)| {
                Proposal {
                    id,
                    name,
                    description,
                    kind,
                    exemplar_count,
                    patch_old_text,
                    patch_new_text,
                }
            },
        )
        .collect())
}

/// `normalizeSkillName`.
pub(crate) fn normalize_skill_name(name: &str) -> String {
    let lower = crate::pipeline::js_trim(name).to_lowercase();
    let mut out = String::new();
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') || out.is_empty() {
            out.push('-');
        }
    }
    let out = out.strip_prefix('-').unwrap_or(&out);
    out.strip_suffix('-').unwrap_or(out).to_owned()
}

/// `approveProposal(id, { userId, name, systemPrompt, actorId })`: the
/// skill written, or `None` when the proposal is no longer open (or not of
/// `user`; anyone's when `None`). The approved skill is embedded after the
/// commit; the approval stands whatever happens there.
pub(crate) async fn approve(
    db: &PgPool,
    id: &str,
    user: Option<&str>,
    opts: &ApproveOptions<'_>,
) -> Result<Option<Approved>, ApproveError> {
    let approved = promote(db, id, user, opts).await?;
    if let Some(a) = &approved {
        embed_approved_skill(db, &a.id, id).await;
    }
    Ok(approved)
}

#[allow(clippy::too_many_lines)] // one transaction
async fn promote(
    db: &PgPool,
    id: &str,
    user: Option<&str>,
    opts: &ApproveOptions<'_>,
) -> Result<Option<Approved>, ApproveError> {
    type Row = (
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT user_id::text, kind::text, name, description, draft_prompt_template,
                target_skill_id, patch_old_text, patch_new_text, base_content_hash, workspace_id::text
           FROM skill_proposals
          WHERE id = $1::uuid AND status IN ('pending', 'candidate')
            AND ($2::uuid IS NULL OR user_id = $2::uuid) LIMIT 1",
    )
    .bind(id)
    .bind(user)
    .fetch_optional(db)
    .await?;
    let Some((owner, kind, name, description, content, target, old, new, base, learned_in)) = row
    else {
        return Ok(None);
    };
    if kind == "patch" {
        if opts.name.is_some() || opts.system_prompt.is_some() || opts.workspace.is_some() {
            return Err(ApproveError::Refused(
                "override",
                "A patch proposal is approved as proposed; it takes no name, content or workspace override."
                    .into(),
            ));
        }
        return apply_patch(db, id, &owner, target, old, new, base).await;
    }
    let place = opts
        .workspace
        .map_or(learned_in, |chosen| chosen.map(str::to_owned));
    if let Some(Some(ws)) = opts.workspace
        && place_of(db, &owner, Some(ws)).await?.is_none()
    {
        return Err(ApproveError::Refused(
            "workspace",
            "Workspace not found".into(),
        ));
    }
    let place = place.as_deref();
    let name = opts.name.map_or(name, str::to_owned);
    let content = opts.system_prompt.map_or(content, str::to_owned);
    // The owner's own words lock the skill against learning patches.
    let owner_written =
        (opts.name.is_some() || opts.system_prompt.is_some()) && opts.actor == Some(owner.as_str());
    let normalized = normalize_skill_name(&name);
    let mut tx = db.begin().await?;
    let duplicate = duplicate_of(&mut tx, &owner, &normalized, place).await?;
    if duplicate.as_ref().is_some_and(|(_, edited)| *edited) {
        return Err(ApproveError::Refused(
            "locked",
            format!(
                "You edited the existing skill \"{name}\", so this proposal will not overwrite it. Reject it, or approve it under another name."
            ),
        ));
    }
    let record = super::skills::row_json();
    let created: Option<(String, String, String)> = match &duplicate {
        // Name and description changed: the stored vector no longer
        // describes the row.
        Some((skill, _)) => sqlx::query_as(AssertSqlSafe(format!(
            "UPDATE skills s SET name = $2, description = $3, content = $4,
                    description_embedding = NULL, description_hash = NULL, updated_at = now(),
                    owner_edited_at = CASE WHEN $5 THEN now() ELSE s.owner_edited_at END
              WHERE s.id = $1 AND s.owner_edited_at IS NULL RETURNING s.id, s.name, {record}"
        )))
        .bind(skill)
        .bind(&name)
        .bind(&description)
        .bind(&content)
        .bind(owner_written)
        .fetch_optional(&mut *tx)
        .await?,
        None => sqlx::query_as(AssertSqlSafe(format!(
            "INSERT INTO skills AS s (id, name, description, content, category, is_system, user_id, owner_edited_at, workspace_id)
             VALUES ($1, $2, $3, $4, 'general', false, $5::uuid, CASE WHEN $6 THEN now() END, $7::uuid)
             RETURNING s.id, s.name, {record}"
        )))
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&name)
        .bind(&description)
        .bind(&content)
        .bind(&owner)
        .bind(owner_written)
        .bind(place)
        .fetch_optional(&mut *tx)
        .await?,
    };
    // The row went away meanwhile: roll back rather than promote into
    // nothing.
    let Some((skill_id, skill_name, record)) = created else {
        return Ok(None);
    };
    // Two approvals racing both read the proposal open; whoever loses the
    // flip rolls their write back.
    if !flip(&mut tx, id, &skill_id, "('pending', 'candidate')").await? {
        return Ok(None);
    }
    follow_skill(&mut tx, &skill_id).await?;
    tx.commit().await?;
    tracing::info!(
        proposal_id = id,
        skill_id = %skill_id,
        merged = duplicate.is_some(),
        "Skill proposal promoted to skill"
    );
    Ok(Some(Approved {
        id: skill_id,
        name: skill_name,
        record,
    }))
}

/// The owner's live skill for the same `place` whose normalized name is
/// `normalized` (id, owner edited), looked up inside the transaction and held
/// until commit: an owner edit landing meanwhile waits, and is not
/// overwritten. A name normalizing to nothing never merges.
async fn duplicate_of(
    tx: &mut sqlx::PgConnection,
    owner: &str,
    normalized: &str,
    place: Option<&str>,
) -> Result<Option<(String, bool)>, sqlx::Error> {
    if normalized.is_empty() {
        return Ok(None);
    }
    sqlx::query_as(
        "SELECT id, owner_edited_at IS NOT NULL FROM skills
          WHERE user_id = $1::uuid AND archived_at IS NULL AND workspace_id IS NOT DISTINCT FROM $3::uuid
            AND trim(both '-' from lower(regexp_replace(name, '[^a-zA-Z0-9]+', '-', 'g'))) = $2
          LIMIT 1 FOR UPDATE",
    )
    .bind(owner)
    .bind(normalized)
    .bind(place)
    .fetch_optional(tx)
    .await
}

/// `ensureSkillEmbeddings({ ids: [skill] })` after an approval: the skill's
/// `name\ndescription` embedded with the bound row's document prefix when
/// its vector is missing or its hash stale. Failures are logged only; a
/// later refill embeds it.
async fn embed_approved_skill(db: &PgPool, skill: &str, proposal: &str) {
    if let Err(err) = embed_skill(db, skill).await {
        if err == octipus_models::embed::NO_EMBEDDING_MODEL {
            tracing::debug!(
                skill_id = skill,
                "No embedding model: approved skill not embedded"
            );
        } else {
            tracing::warn!(proposal_id = proposal, skill_id = skill, %err,
                "Approved skill could not be embedded; it is embedded by a later refill");
        }
    }
}

async fn embed_skill(db: &PgPool, skill: &str) -> Result<(), String> {
    let found: Option<(String, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT name, description, description_hash, description_embedding IS NULL FROM skills WHERE id = $1",
    )
    .bind(skill)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((name, description, hash, missing)) = found else {
        return Ok(());
    };
    let text = format!("{name}\n{description}");
    let want = format!("{:x}", Sha256::digest(&text));
    if is_external(skill) || (!missing && hash.as_deref() == Some(want.as_str())) {
        return Ok(());
    }
    let vector = crate::note_embed::embed_document(&text, skill_content(db, skill).await).await?;
    sqlx::query(
        "UPDATE skills SET description_embedding = $2::vector, description_hash = $3, updated_at = now() WHERE id = $1",
    )
    .bind(skill)
    .bind(serde_json::to_string(&vector).map_err(|e| e.to_string())?)
    .bind(&want)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// What a proposed skill carries, by its source refs: the conversations it was
/// learned from. A ref that names none is unclear, and so is no ref at all.
pub(crate) async fn refs_content(db: &PgPool, refs: &[String]) -> Content {
    if refs.is_empty() {
        return Content::of_level(None);
    }
    let mut content = Content::unprotected();
    for r in refs {
        let session = match r.strip_prefix("trajectory:") {
            Some(run) => sqlx::query_scalar(
                "SELECT root_session_id::text FROM trajectory_runs WHERE id::text = $1",
            )
            .bind(run)
            .fetch_optional(db)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, run, "The conversation of a trajectory run could not be read; it counts as unclear");
                None
            }),
            None => session_of_ref(r).map(str::to_owned),
        };
        content = content.and(match session {
            Some(id) => Content::written_in([id]),
            None => Content::of_level(None),
        });
    }
    content
}

/// What the proposal `id` carries: the conversations recorded with it, or, for
/// one from before they were, those its source refs name.
pub(crate) async fn proposal_content(db: &PgPool, id: &str) -> Content {
    let found: Result<Vec<Learned>, _> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LEARNED_SQL} WHERE id::text = $1"
    )))
    .bind(id)
    .fetch_all(db)
    .await;
    learned_content(db, found, id)
        .await
        .unwrap_or_else(|| Content::of_level(None))
}

/// `(written_in, written_level, source_refs)` of a proposal.
type Learned = (Vec<String>, Option<i16>, String);
const LEARNED_SQL: &str = "SELECT written_in::text[], written_level,
    (CASE WHEN jsonb_array_length(source_refs) = 0 AND source_ref IS NOT NULL
          THEN jsonb_build_array(source_ref) ELSE source_refs END)::text FROM skill_proposals";

/// What the proposals `found` for `id` carry together; `None`: there are none.
async fn learned_content(
    db: &PgPool,
    found: Result<Vec<Learned>, sqlx::Error>,
    id: &str,
) -> Option<Content> {
    let found = match found {
        Ok(found) => found,
        Err(err) => {
            tracing::warn!(%err, id, "The source of a skill could not be read; it counts as unclear");
            return Some(Content::of_level(None));
        }
    };
    let mut content: Option<Content> = None;
    for (ids, level, refs) in found {
        let one = if let Some(written) = crate::protection_policy::written(ids, level) {
            written
        } else {
            let refs: Vec<String> = serde_json::from_str(&refs).unwrap_or_default();
            refs_content(db, &refs).await
        };
        content = Some(content.map_or_else(|| one.clone(), |c| c.and(one.clone())));
    }
    content
}

/// What a live skill carries: what the proposals it came from do. One a person
/// wrote or that ships with the install carries no level.
async fn skill_content(db: &PgPool, skill: &str) -> Content {
    let found: Result<Vec<Learned>, _> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LEARNED_SQL} WHERE promoted_skill_id = $1"
    )))
    .bind(skill)
    .fetch_all(db)
    .await;
    learned_content(db, found, skill)
        .await
        .unwrap_or_else(Content::unprotected)
}

async fn flip(
    tx: &mut sqlx::PgConnection,
    id: &str,
    skill: &str,
    open: &str,
) -> Result<bool, sqlx::Error> {
    let flipped: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE skill_proposals SET status = 'promoted', promoted_skill_id = $2
          WHERE id = $1::uuid AND status IN {open} RETURNING id::text"
    )))
    .bind(id)
    .bind(skill)
    .fetch_optional(tx)
    .await?;
    Ok(flipped.is_some())
}

/// The proposals a skill came from say what it carries, and those that would
/// change it are about its text, so they are where the skill is: one that applies to everything stays when the workspace it was
/// learned in is deleted.
pub(crate) async fn follow_skill(
    tx: &mut sqlx::PgConnection,
    skill: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE skill_proposals p SET workspace_id = s.workspace_id FROM skills s
          WHERE s.id = $1 AND s.id IN (p.promoted_skill_id, p.target_skill_id)
            AND p.workspace_id IS DISTINCT FROM s.workspace_id",
    )
    .bind(skill)
    .execute(tx)
    .await?;
    Ok(())
}

/// `applySkillPatch`: `content` with the one occurrence of `old` replaced.
fn apply_skill_patch(content: &str, old: &str, new: &str) -> Result<String, &'static str> {
    if old.is_empty() {
        return Err("oldText must not be empty");
    }
    let Some(at) = content.find(old) else {
        return Err(
            "oldText does not occur in the skill's current content (exact match, no normalisation)",
        );
    };
    let next = content[at..].chars().next().map_or(0, char::len_utf8);
    if content[at + next..].contains(old) {
        return Err(
            "oldText occurs more than once in the skill; include enough surrounding text to match exactly one passage",
        );
    }
    Ok(format!(
        "{}{new}{}",
        &content[..at],
        &content[at + old.len()..]
    ))
}

/// `applyPatch`: the skill must still be an unedited learned skill of the
/// proposal's owner, with exactly the content the patch was made against.
async fn apply_patch(
    db: &PgPool,
    id: &str,
    owner: &str,
    target: Option<String>,
    old: Option<String>,
    new: Option<String>,
    base: Option<String>,
) -> Result<Option<Approved>, ApproveError> {
    type Row = (
        String,
        bool,
        Option<String>,
        bool,
        Option<String>,
        Option<String>,
    );
    let (Some(target), Some(old), Some(new), Some(base)) =
        (target, old, new, base.filter(|b| !b.is_empty()))
    else {
        return Err(ApproveError::Refused(
            "invalid",
            "This patch proposal is incomplete; reject it.".into(),
        ));
    };
    let refuse = |code, m: &str| {
        Err(ApproveError::Refused(
            code,
            format!("{m}; reject this patch."),
        ))
    };
    let mut tx = db.begin().await?;
    let current: Option<Row> = sqlx::query_as(
        "SELECT id, is_system, user_id::text, archived_at IS NOT NULL,
                to_char(owner_edited_at AT TIME ZONE 'UTC', 'YYYY-MM-DD'), content
           FROM skills WHERE id = $1 LIMIT 1 FOR UPDATE",
    )
    .bind(&target)
    .fetch_optional(&mut *tx)
    .await?;
    // `assertPatchable`.
    let Some((skill, system, skill_owner, archived, edited, content)) = current else {
        return refuse("missing", "The skill no longer exists");
    };
    if is_external(&skill) {
        return refuse(
            "invalid",
            "Mounted filesystem (SKILL.md) skills are read-only in Octipus; patch the source file",
        );
    }
    if system {
        return refuse(
            "invalid",
            "Built-in system skills are not learned skills and take no patch proposals",
        );
    }
    if skill_owner.as_deref() != Some(owner) {
        return refuse(
            "invalid",
            "Only the owner's own learned skills take patch proposals",
        );
    }
    if archived {
        return refuse("invalid", "The skill is archived");
    }
    if let Some(day) = edited {
        return refuse(
            "locked",
            &format!("The owner edited this skill ({day}); it is locked against automatic changes"),
        );
    }
    let hash = format!(
        "{:x}",
        Sha256::digest(content.as_deref().unwrap_or_default())
    );
    if hash != base {
        return Err(ApproveError::Refused("stale", "The skill changed after this patch was proposed, so it was not applied. Reject it; a later learning check can propose a patch against the current text.".into()));
    }
    let patched = match apply_skill_patch(content.as_deref().unwrap_or_default(), &old, &new) {
        Ok(p) => p,
        Err(m) => return refuse("invalid", m),
    };
    // Content only: name, description and the stored embedding stay.
    let updated: Option<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "UPDATE skills s SET content = $2, updated_at = now()
          WHERE s.id = $1 AND s.owner_edited_at IS NULL AND s.content IS NOT DISTINCT FROM $3
          RETURNING s.name, {}",
        super::skills::row_json()
    )))
    .bind(&skill)
    .bind(&patched)
    .bind(&content)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((name, record)) = updated else {
        return Err(ApproveError::Refused("stale", "The skill changed while this patch was being applied, so it was not applied. Reject it.".into()));
    };
    if !flip(&mut tx, id, &skill, "('pending')").await? {
        return Ok(None);
    }
    tx.commit().await?;
    tracing::info!(proposal_id = id, skill_id = %skill, "Skill patch proposal applied");
    Ok(Some(Approved {
        id: skill,
        name,
        record,
    }))
}

/// `rejectProposal(id, user)`: reject an open proposal and the rows merged
/// into it, suppressed for 90 days; the suppression date (`YYYY-MM-DD`), or
/// `None` when it is not an open proposal of `user`.
pub(crate) async fn reject(
    db: &PgPool,
    id: &str,
    user: &str,
) -> Result<Option<String>, sqlx::Error> {
    let (rejected, until) = reject_open(db, &[id.to_owned()], Some(user)).await?;
    Ok((!rejected.is_empty()).then(|| until.format("%Y-%m-%d").to_string()))
}

/// `rejectOpen(ids, owner)`: reject the open proposals among `ids` (of
/// `owner`; anyone's when `None`) and the rows merged into them, in one
/// transaction. The ids rejected, in the order asked, and the suppression
/// end (`new Date(Date.now() + 90 days)`, millisecond precision).
async fn reject_open(
    db: &PgPool,
    ids: &[String],
    owner: Option<&str>,
) -> Result<(Vec<String>, chrono::DateTime<chrono::Utc>), sqlx::Error> {
    let now = chrono::Utc::now();
    let until = chrono::DateTime::from_timestamp_millis(now.timestamp_millis()).unwrap_or(now)
        + chrono::Duration::days(REJECT_SUPPRESSION_DAYS);
    let valid: Vec<&String> = ids.iter().filter(|id| is_uuid(id)).collect();
    if valid.is_empty() {
        return Ok((vec![], until));
    }
    let until_iso = until.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let mut tx = db.begin().await?;
    let targets: Vec<String> = sqlx::query_scalar(
        "UPDATE skill_proposals SET status = 'rejected', rejected_until = $3::timestamptz
          WHERE id = ANY($1::uuid[]) AND status IN ('pending', 'candidate')
            AND ($2::uuid IS NULL OR user_id = $2::uuid)
          RETURNING id::text",
    )
    .bind(&valid)
    .bind(owner)
    .bind(&until_iso)
    .fetch_all(&mut *tx)
    .await?;
    if !targets.is_empty() {
        let absorbed = sqlx::query(
            "UPDATE skill_proposals SET status = 'rejected', rejected_until = $2::timestamptz
              WHERE merged_into_id = ANY($1::uuid[]) AND status = 'merged'",
        )
        .bind(&targets)
        .bind(&until_iso)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if absorbed > 0 {
            tracing::info!(
                ?targets,
                absorbed,
                "Rejected the proposals merged into rejected skill proposals"
            );
        }
    }
    tx.commit().await?;
    // Node compares the ids as given with the returned (lower-case) ones.
    let done: HashSet<&String> = targets.iter().collect();
    Ok((
        valid
            .into_iter()
            .filter(|id| done.contains(id))
            .cloned()
            .collect(),
        until,
    ))
}

// ── HTTP: src/api/routes/skill-proposals.ts ─────────────────────────────

/// `ownerFilter`: the caller's id, `None` for an admin or the system.
fn owner_filter(principal: &Principal) -> Option<&str> {
    principal
        .user
        .as_ref()
        .filter(|u| !u.is_admin && u.id != "system")
        .map(|u| u.id.as_str())
}

/// `toProposalViews` columns of a `skill_proposals` row (alias `p`), the
/// nearest live skill (`sim_*`, `similarSkillsOf`) and, for a patch, its
/// skill's current content (`withPatchContext`).
const VIEW_SQL: &str = r#"SELECT json_build_object('id', p.id, 'userId', p.user_id, 'workspaceId', p.workspace_id,
    'fingerprint', p.fingerprint, 'name', p.name, 'description', p.description,
    'draftPromptTemplate', p.draft_prompt_template, 'exemplarCount', p.exemplar_count,
    'lastExemplarAt', to_char(p.last_exemplar_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'kind', p.kind, 'sourceRef', p.source_ref, 'status', p.status,
    'createdAt', to_char(p.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'targetSkillId', p.target_skill_id, 'patchOldText', p.patch_old_text,
    'patchNewText', p.patch_new_text, 'baseContentHash', p.base_content_hash,
    'promotedSkillId', p.promoted_skill_id, 'sourceRefs', p.source_refs, 'signal', p.signal,
    'previousDraft', p.previous_draft,
    'surfacedAt', to_char(p.surfaced_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'mergedIntoId', p.merged_into_id)::text,
  sim.id, sim.name, sim.similarity::float8,
  p.kind = 'patch' AND p.target_skill_id IS NOT NULL, t.content
FROM skill_proposals p
LEFT JOIN LATERAL (
  SELECT k.id, k.name, 1 - (k.description_embedding <=> p.embedding) AS similarity
    FROM skills k
   WHERE (k.user_id = p.user_id OR k.is_system = true) AND k.archived_at IS NULL
     AND (k.workspace_id IS NULL OR k.workspace_id = p.workspace_id)
     AND k.description_embedding IS NOT NULL
     AND vector_dims(k.description_embedding) = vector_dims(p.embedding)
   ORDER BY k.description_embedding <=> p.embedding LIMIT 1
) sim ON p.embedding IS NOT NULL AND p.kind <> 'patch'
LEFT JOIN skills t ON t.id = p.target_skill_id AND p.kind = 'patch'"#;

type ViewRow = (
    String,
    Option<String>,
    Option<String>,
    Option<f64>,
    bool,
    Option<String>,
);

/// The conversation a source ref names (`…session:<id>`).
fn session_of_ref(r: &str) -> Option<&str> {
    // `/(?:^|:)session:(.+)$/`: the first `session:` at the start or after a
    // colon whose rest is one non-empty line.
    r.match_indices("session:")
        .filter(|(i, _)| *i == 0 || r.as_bytes()[i - 1] == b':')
        .map(|(i, m)| &r[i + m.len()..])
        .find(|rest| !rest.is_empty() && !rest.contains(['\n', '\r', '\u{2028}', '\u{2029}']))
}

/// `sessionCountOf`: distinct sessions and other refs.
fn session_count(refs: &Value) -> usize {
    let mut seen = HashSet::new();
    for r in refs.as_array().into_iter().flatten() {
        let r = r.as_str().unwrap_or_default();
        seen.insert(
            session_of_ref(r).map_or_else(|| format!("ref:{r}"), |s| format!("session:{s}")),
        );
    }
    seen.len()
}

/// `toProposalViews` of rows read through [`VIEW_SQL`].
fn views(found: Vec<ViewRow>, related: f64) -> Result<Vec<Value>, Failure> {
    let mut out = Vec::with_capacity(found.len());
    for (text, sim_id, sim_name, similarity, patch, content) in found {
        let mut view = rows(&[text])?.remove(0);
        let sessions = session_count(&view["sourceRefs"]);
        view["sessionCount"] = json!(sessions);
        view["similarSkill"] = match (sim_id, sim_name, similarity) {
            (Some(id), Some(name), Some(s)) if s >= related => {
                json!({ "id": id, "name": name, "similarity": (s * 1000.0).round() / 1000.0 })
            }
            _ => Value::Null,
        };
        if patch {
            let hash = format!(
                "{:x}",
                Sha256::digest(content.as_deref().unwrap_or_default())
            );
            view["stale"] = json!(view["baseContentHash"].as_str() != Some(hash.as_str()));
            view["currentContent"] = json!(content);
        }
        out.push(view);
    }
    Ok(out)
}

/// `learning.relatedSimilarity` (default 0.70).
async fn related_similarity(state: &AppState) -> f64 {
    let settings = match &state.native {
        Some(n) => n.settings().current().await,
        None => None,
    };
    settings
        .and_then(|s| {
            s.service
                .get("learning.relatedSimilarity")
                .and_then(Value::as_f64)
        })
        .unwrap_or(0.70)
}

/// `GET /api/skills/proposals`: the open proposals (candidates too with
/// `include=candidates`) and the candidate count, of the selected workspace
/// and of none, or of every workspace with `allWorkspaces=true`. Any other
/// `include` value is a 422.
pub(crate) async fn list_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    let q = super::notifications::query_map(query.as_deref());
    let candidates = match q.get("include").map(String::as_str) {
        None => false,
        Some("candidates") => true,
        Some(_) => return Err(Failure::Validation("query".into())),
    };
    let owner = owner_filter(&principal);
    let ws = super::skills::reach(&principal, query.as_deref());
    let db = state.db()?;
    let statuses: &[&str] = if candidates {
        &["pending", "candidate"]
    } else {
        &["pending"]
    };
    let found: Vec<ViewRow> = sqlx::query_as(AssertSqlSafe(format!(
        "{VIEW_SQL} WHERE p.status::text = ANY($1) AND ($2::uuid IS NULL OR p.user_id = $2::uuid)
            AND {}
          ORDER BY (p.status = 'candidate'), p.exemplar_count DESC, p.created_at ASC, p.id ASC",
        workspace_rule("p.workspace_id", "$3")
    )))
    .bind(statuses)
    .bind(owner)
    .bind(&ws)
    .fetch_all(db)
    .await?;
    let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM skill_proposals
          WHERE status = 'candidate' AND ($1::uuid IS NULL OR user_id = $1::uuid) AND {}",
        workspace_rule("workspace_id", "$2")
    )))
    .bind(owner)
    .bind(&ws)
    .fetch_one(db)
    .await?;
    let proposals = views(found, related_similarity(&state).await)?;
    Ok(Reply::ok(
        json!({ "proposals": proposals, "candidateCount": count }),
    ))
}

/// `POST /api/skills/proposals/bulk-reject`: `{ ids }` (1–100 non-empty
/// strings); duplicates count once.
pub(crate) async fn bulk_reject_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let invalid = || Failure::Validation("body".into());
    let ids = b.get("ids").and_then(Value::as_array).ok_or_else(invalid)?;
    if !(1..=100).contains(&ids.len()) {
        return Err(invalid());
    }
    let mut unique: Vec<String> = vec![];
    for id in ids {
        let id = id.as_str().filter(|s| !s.is_empty()).ok_or_else(invalid)?;
        if !unique.iter().any(|u| u == id) {
            unique.push(id.to_owned());
        }
    }
    let (rejected, _) = reject_open(state.db()?, &unique, owner_filter(&principal)).await?;
    let not_found: Vec<&String> = unique.iter().filter(|id| !rejected.contains(id)).collect();
    Ok(Reply::ok(
        json!({ "rejected": rejected, "notFound": not_found }),
    ))
}

/// `POST /api/skills/proposals/{id}/approve`: optional body `{ name?,
/// systemPrompt?, workspaceId? }` (an empty body is none; `workspaceId: null`
/// makes the skill apply to everything). `skill` is the whole row the
/// approval wrote; a refusal keeps the proposal pending and says why.
pub(crate) async fn approve_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = if bytes.is_empty() {
        serde_json::Map::new()
    } else {
        body_object(&bytes)?
    };
    let opts = ApproveOptions {
        name: opt_str(&b, "name")?,
        system_prompt: opt_str(&b, "systemPrompt")?,
        actor: principal.user.as_ref().map(|u| u.id.as_str()),
        workspace: super::skills::place(&b)?,
    };
    match approve(state.db()?, &id, owner_filter(&principal), &opts).await {
        Ok(None) => Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "proposal not found or not open" }),
        )),
        Ok(Some(a)) => {
            let record = rows(&[a.record])?.remove(0);
            Ok(Reply::ok(json!({
                "promoted": true, "kind": "skill", "id": a.id, "name": a.name, "skill": record,
            })))
        }
        Err(ApproveError::Refused(code, error)) => Ok(Reply::status(
            match code {
                "override" => StatusCode::BAD_REQUEST,
                "workspace" => StatusCode::NOT_FOUND,
                _ => StatusCode::CONFLICT,
            },
            json!({ "error": error, "code": code }),
        )),
        Err(ApproveError::Db(e)) => Err(e.into()),
    }
}

/// `POST /api/skills/proposals/{id}/reject`.
pub(crate) async fn reject_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
) -> Result<Reply, Failure> {
    let (rejected, until) = reject_open(state.db()?, &[id], owner_filter(&principal)).await?;
    Ok(if rejected.is_empty() {
        Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "proposal not found or not open" }),
        )
    } else {
        Reply::ok(json!({
            "rejected": true,
            "suppressedUntil": until.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        }))
    })
}

/// `POST /api/skills/proposals/{id}/surface`: a candidate of the caller
/// becomes pending, `surfaced_at` now.
pub(crate) async fn surface_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
) -> Result<Reply, Failure> {
    let not_found = || {
        Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "proposal not found or not a candidate" }),
        )
    };
    if !is_uuid(&id) {
        return Ok(not_found());
    }
    let db = state.db()?;
    let surfaced: Option<String> = sqlx::query_scalar(
        "UPDATE skill_proposals SET status = 'pending', surfaced_at = date_trunc('milliseconds', clock_timestamp())
          WHERE id = $1::uuid AND status = 'candidate' AND ($2::uuid IS NULL OR user_id = $2::uuid)
          RETURNING user_id::text",
    )
    .bind(&id)
    .bind(owner_filter(&principal))
    .fetch_optional(db)
    .await?;
    let Some(owner) = surfaced else {
        return Ok(not_found());
    };
    tracing::info!(proposal_id = %id, user_id = %owner, "Skill proposal surfaced by its owner");
    let found: Vec<ViewRow> =
        sqlx::query_as(AssertSqlSafe(format!("{VIEW_SQL} WHERE p.id = $1::uuid")))
            .bind(&id)
            .fetch_all(db)
            .await?;
    let proposal = views(found, related_similarity(&state).await)?.pop();
    Ok(Reply::ok(json!({ "surfaced": true, "proposal": proposal })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_and_names_follow_node() {
        assert_eq!(normalize_skill_name("  Deploy App!! v2 "), "deploy-app-v2");
        assert_eq!(normalize_skill_name("---"), "");
        assert_eq!(normalize_skill_name("Über Café"), "ber-caf");
        assert_eq!(apply_skill_patch("a b c", "b", "x"), Ok("a x c".into()));
        assert!(apply_skill_patch("aa", "a", "x").is_err());
        assert!(
            apply_skill_patch("aaa", "aa", "x").is_err(),
            "overlapping occurrences count twice"
        );
        assert!(apply_skill_patch("abc", "", "x").is_err());
        assert!(apply_skill_patch("abc", "z", "x").is_err());
    }

    #[test]
    fn session_count_follows_node() {
        let refs = json!([
            "trajectory:a:session:s1",
            "session:s1",
            "x:session:s2",
            "dir/notes",
            "dir/notes",
            "notsession:s3",
            "a:session:",
            "a:session:x\ny:session:z",
        ]);
        // s1, s2, ref:dir/notes, ref:notsession:s3, ref:a:session:, session:z
        assert_eq!(session_count(&refs), 6);
    }
}
