//! Distilled-skill proposals: list, approve (promote) and reject, the part
//! of src/services/skill-proposal-service.ts the gateway's `/proposals`
//! command uses (with src/skills/patch.ts for patch proposals).
//!
//! The promotion inserts or merges the skill and flips the proposal in one
//! transaction, so a failure never leaves a skill with its proposal still
//! open (re-approvable into a duplicate).

use sha2::{Digest, Sha256};
use sqlx::PgPool;

use super::skill_registry::is_external;
use crate::pipeline::workspace::is_uuid;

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

/// Why an approval was not applied (`ProposalRefusedError`), or a failure.
pub(crate) enum ApproveError {
    Refused(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for ApproveError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// `listPendingProposals(user, { order: 'surfaced' })`: oldest shown first,
/// so a row number names the row the user read.
pub(crate) async fn list_pending(db: &PgPool, user: &str) -> Result<Vec<Proposal>, sqlx::Error> {
    type Row = (
        String,
        String,
        String,
        String,
        i32,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id::text, name, description, kind::text, exemplar_count, patch_old_text, patch_new_text
           FROM skill_proposals WHERE status = 'pending' AND user_id = $1::uuid
          ORDER BY (status = 'candidate'), coalesce(surfaced_at, created_at) ASC, created_at ASC, id ASC",
    )
    .bind(user)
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
fn normalize_skill_name(name: &str) -> String {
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

/// `approveProposal(id, { userId })`: the skill's name, or `None` when the
/// proposal is no longer open.
pub(crate) async fn approve(
    db: &PgPool,
    id: &str,
    user: &str,
) -> Result<Option<String>, ApproveError> {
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
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT user_id::text, kind::text, name, description, draft_prompt_template,
                target_skill_id, patch_old_text, patch_new_text, base_content_hash
           FROM skill_proposals
          WHERE id = $1::uuid AND status IN ('pending', 'candidate') AND user_id = $2::uuid LIMIT 1",
    )
    .bind(id)
    .bind(user)
    .fetch_optional(db)
    .await?;
    let Some((owner, kind, name, description, content, target, old, new, base)) = row else {
        return Ok(None);
    };
    if kind == "patch" {
        return apply_patch(db, id, &owner, target, old, new, base).await;
    }
    let normalized = normalize_skill_name(&name);
    let mut tx = db.begin().await?;
    // Looked up inside the transaction and held until commit: an owner edit
    // landing meanwhile waits, and is not overwritten. A name normalizing
    // to nothing never merges.
    let duplicate: Option<(String, bool)> = if normalized.is_empty() {
        None
    } else {
        sqlx::query_as(
            "SELECT id, owner_edited_at IS NOT NULL FROM skills
              WHERE user_id = $1::uuid AND archived_at IS NULL
                AND trim(both '-' from lower(regexp_replace(name, '[^a-zA-Z0-9]+', '-', 'g'))) = $2
              LIMIT 1 FOR UPDATE",
        )
        .bind(&owner)
        .bind(&normalized)
        .fetch_optional(&mut *tx)
        .await?
    };
    if duplicate.as_ref().is_some_and(|(_, edited)| *edited) {
        return Err(ApproveError::Refused(format!(
            "You edited the existing skill \"{name}\", so this proposal will not overwrite it. Reject it, or approve it under another name."
        )));
    }
    let created: Option<(String, String)> = match &duplicate {
        // Name and description changed: the stored vector no longer
        // describes the row.
        Some((skill, _)) => sqlx::query_as(
            "UPDATE skills SET name = $2, description = $3, content = $4,
                    description_embedding = NULL, description_hash = NULL, updated_at = now()
              WHERE id = $1 AND owner_edited_at IS NULL RETURNING id, name",
        )
        .bind(skill)
        .bind(&name)
        .bind(&description)
        .bind(&content)
        .fetch_optional(&mut *tx)
        .await?,
        None => sqlx::query_as(
            "INSERT INTO skills (id, name, description, content, category, is_system, user_id, owner_edited_at)
             VALUES ($1, $2, $3, $4, 'general', false, $5::uuid, NULL) RETURNING id, name",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&name)
        .bind(&description)
        .bind(&content)
        .bind(&owner)
        .fetch_optional(&mut *tx)
        .await?,
    };
    // The row went away meanwhile: roll back rather than promote into
    // nothing.
    let Some((skill_id, skill_name)) = created else {
        return Ok(None);
    };
    // Two approvals racing both read the proposal open; whoever loses the
    // flip rolls their write back.
    if !flip(&mut tx, id, &skill_id, "('pending', 'candidate')").await? {
        return Ok(None);
    }
    tx.commit().await?;
    tracing::info!(
        proposal_id = id,
        skill_id = %skill_id,
        merged = duplicate.is_some(),
        "Skill proposal promoted to skill"
    );
    // ponytail: no skill embedding in Rust yet; Node embeds here and keeps
    // the approval when that fails, so a later refill embeds it.
    Ok(Some(skill_name))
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
) -> Result<Option<String>, ApproveError> {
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
            "This patch proposal is incomplete; reject it.".into(),
        ));
    };
    let refuse = |m: &str| Err(ApproveError::Refused(format!("{m}; reject this patch.")));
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
        return refuse("The skill no longer exists");
    };
    if is_external(&skill) {
        return refuse(
            "Mounted filesystem (SKILL.md) skills are read-only in Octipus; patch the source file",
        );
    }
    if system {
        return refuse("Built-in system skills are not learned skills and take no patch proposals");
    }
    if skill_owner.as_deref() != Some(owner) {
        return refuse("Only the owner's own learned skills take patch proposals");
    }
    if archived {
        return refuse("The skill is archived");
    }
    if let Some(day) = edited {
        return refuse(&format!(
            "The owner edited this skill ({day}); it is locked against automatic changes"
        ));
    }
    let hash = format!(
        "{:x}",
        Sha256::digest(content.as_deref().unwrap_or_default())
    );
    if hash != base {
        return Err(ApproveError::Refused("The skill changed after this patch was proposed, so it was not applied. Reject it; a later learning check can propose a patch against the current text.".into()));
    }
    let patched = match apply_skill_patch(content.as_deref().unwrap_or_default(), &old, &new) {
        Ok(p) => p,
        Err(m) => return refuse(m),
    };
    // Content only: name, description and the stored embedding stay.
    let updated: Option<String> = sqlx::query_scalar(
        "UPDATE skills SET content = $2, updated_at = now()
          WHERE id = $1 AND owner_edited_at IS NULL AND content IS NOT DISTINCT FROM $3 RETURNING name",
    )
    .bind(&skill)
    .bind(&patched)
    .bind(&content)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(name) = updated else {
        return Err(ApproveError::Refused("The skill changed while this patch was being applied, so it was not applied. Reject it.".into()));
    };
    if !flip(&mut tx, id, &skill, "('pending')").await? {
        return Ok(None);
    }
    tx.commit().await?;
    tracing::info!(proposal_id = id, skill_id = %skill, "Skill patch proposal applied");
    Ok(Some(name))
}

/// `rejectProposal(id, user)`: reject an open proposal and the rows merged
/// into it, suppressed for 90 days; the suppression date (`YYYY-MM-DD`), or
/// `None` when it is not an open proposal of `user`.
pub(crate) async fn reject(
    db: &PgPool,
    id: &str,
    user: &str,
) -> Result<Option<String>, sqlx::Error> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let until = chrono::Utc::now() + chrono::Duration::days(REJECT_SUPPRESSION_DAYS);
    let mut tx = db.begin().await?;
    let rejected: Option<String> = sqlx::query_scalar(
        "UPDATE skill_proposals SET status = 'rejected', rejected_until = $3::timestamptz
          WHERE id = $1::uuid AND status IN ('pending', 'candidate') AND user_id = $2::uuid
          RETURNING id::text",
    )
    .bind(id)
    .bind(user)
    .bind(until.to_rfc3339())
    .fetch_optional(&mut *tx)
    .await?;
    if rejected.is_none() {
        return Ok(None);
    }
    let absorbed = sqlx::query(
        "UPDATE skill_proposals SET status = 'rejected', rejected_until = $2::timestamptz
          WHERE merged_into_id = $1::uuid AND status = 'merged'",
    )
    .bind(id)
    .bind(until.to_rfc3339())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    if absorbed > 0 {
        tracing::info!(
            target_id = id,
            absorbed,
            "Rejected the proposals merged into rejected skill proposals"
        );
    }
    Ok(Some(until.format("%Y-%m-%d").to_string()))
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
}
