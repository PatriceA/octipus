//! Slug rules (src/shared/artifacts.ts) and slug conflicts
//! (src/core/artifacts/slug.ts), answered the same way by the REST API, the
//! agent tool and the web app: a typed conflict naming the slug and offering
//! a free one. Within a workspace the unique index decides; across
//! workspaces only public artifacts collide (`/a/<slug>` names no workspace).

use std::collections::HashSet;

use serde::Serialize;
use sqlx::PgPool;
use unicode_normalization::UnicodeNormalization;

use crate::Result;
use crate::repository::{public_slug_held_elsewhere, slugs_with_base};

const MAX_SUFFIX: u32 = 99;

/// `ARTIFACT_SLUG_RE`: lowercase letters, digits and dashes, 1–64 chars, no
/// dash at either end.
#[must_use]
pub fn is_valid_slug(slug: &str) -> bool {
    let b = slug.as_bytes();
    (1..=64).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

/// `slugFromTitle`: NFKD, lowercased, runs of anything else as one dash,
/// trimmed of dashes, at most 64 characters. May be empty.
#[must_use]
pub fn slug_from_title(title: &str) -> String {
    let lower = title.nfkd().collect::<String>().to_lowercase();
    let mut out = String::new();
    let mut gap = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if gap && !out.is_empty() {
                out.push('-');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    // ASCII only from here: byte slicing is character slicing.
    out.truncate(64);
    out.trim_end_matches('-').to_owned()
}

/// `SlugConflictCode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SlugConflictCode {
    SlugTaken,
    PublicSlugTaken,
}

/// The 409 body of a slug conflict (`SlugConflict`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlugConflict {
    pub error: String,
    pub code: SlugConflictCode,
    pub slug: String,
    pub suggested_slug: Option<String>,
}

/// `suggestFreeSlug`: `<base>-2` … `-99`, the first one free (and, when
/// `public`, not another workspace's public link), trimmed to 64 characters.
///
/// # Errors
/// Database failures.
pub async fn suggest_free_slug(
    db: &PgPool,
    workspace_id: &str,
    slug: &str,
    public: bool,
) -> Result<Option<String>> {
    // `slug.replace(/-\d+$/, '') || slug`
    let stripped = slug
        .rfind('-')
        .filter(|&i| i + 1 < slug.len() && slug[i + 1..].bytes().all(|b| b.is_ascii_digit()))
        .map_or(slug, |i| &slug[..i]);
    let base = if stripped.is_empty() { slug } else { stripped };
    let taken: HashSet<String> = slugs_with_base(db, workspace_id, base)
        .await?
        .into_iter()
        .collect();
    for n in 2..=MAX_SUFFIX {
        let suffix = format!("-{n}");
        // `base.slice(0, 64 - suffix.length)` in UTF-16 units.
        let head = &base[..octipus_models::js::utf16_to_byte(base, 64 - suffix.len())];
        let candidate = format!("{}{suffix}", head.trim_end_matches('-'));
        if !is_valid_slug(&candidate) || taken.contains(&candidate) {
            continue;
        }
        if public && public_slug_held_elsewhere(db, &candidate, workspace_id).await? {
            continue;
        }
        return Ok(Some(candidate));
    }
    Ok(None)
}

/// `slugTakenConflict`: the slug is already used in the workspace.
///
/// # Errors
/// Database failures.
pub async fn slug_taken_conflict(
    db: &PgPool,
    workspace_id: &str,
    slug: &str,
    public: bool,
) -> Result<SlugConflict> {
    Ok(SlugConflict {
        error: format!("slug \"{slug}\" is already used in this workspace"),
        code: SlugConflictCode::SlugTaken,
        slug: slug.to_owned(),
        suggested_slug: suggest_free_slug(db, workspace_id, slug, public).await?,
    })
}

/// `publicSlugConflict`: making an artifact of `workspace_id` public under
/// `slug` would share another workspace's public link; `None` when free.
///
/// # Errors
/// Database failures.
pub async fn public_slug_conflict(
    db: &PgPool,
    workspace_id: &str,
    slug: &str,
) -> Result<Option<SlugConflict>> {
    if !public_slug_held_elsewhere(db, slug, workspace_id).await? {
        return Ok(None);
    }
    Ok(Some(SlugConflict {
        error: format!(
            "slug \"{slug}\" is already the public link of an artifact in another workspace; a public artifact needs a slug of its own"
        ),
        code: SlugConflictCode::PublicSlugTaken,
        slug: slug.to_owned(),
        suggested_slug: suggest_free_slug(db, workspace_id, slug, true).await?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(
            slug_from_title("  Café Über—Report 2026! "),
            "cafe-u-ber-report-2026"
        );
        assert_eq!(slug_from_title("€€€"), "");
        assert!(
            is_valid_slug("a")
                && is_valid_slug("a-1")
                && !is_valid_slug("-a")
                && !is_valid_slug("A")
        );
        assert_eq!(
            slug_from_title(&format!("{}-b", "a".repeat(63))),
            "a".repeat(63)
        );
    }
}
