//! The part of `ArtifactsRepository` (src/db/repositories/artifacts-repository.ts)
//! the version writer, slugs, share links and viewer access use. The
//! statements are Node's; rows serialise as Node's JSON does (uuids as text,
//! times as `toISOString()`).

use std::sync::LazyLock;

use regress::Regex;
use serde::Serialize;
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{FromRow, PgPool, Row};

use crate::{Error, Result, now_ms};

macro_rules! iso {
    ($col:literal) => {
        concat!(
            "to_char(",
            $col,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS ",
            $col
        )
    };
}

/// The `artifacts` columns as [`Artifact`] reads them.
pub const ARTIFACT_COLUMNS: &str = concat!(
    "id::text AS id, slug, workspace_id::text AS workspace_id, created_by_user_id::text AS created_by_user_id, ",
    "created_by_agent_id, title, type::text AS type, visibility::text AS visibility, ",
    "current_version_id::text AS current_version_id, network, allowed_embed_origins::text AS allowed_embed_origins, metadata::text AS metadata, ",
    iso!("created_at"),
    ", ",
    iso!("updated_at"),
    ", ",
    iso!("deleted_at"),
    ", ",
    iso!("last_viewed_at")
);

const VERSION_COLUMNS: &str = concat!(
    "id::text AS id, artifact_id::text AS artifact_id, html_template, js_bundle_sha256, css, schema_json, ",
    "change_summary, created_by_user_id::text AS created_by_user_id, ",
    iso!("created_at")
);

const SHARE_LINK_COLUMNS: &str = concat!(
    "id::text AS id, artifact_id::text AS artifact_id, token_hash, scope_json::text AS scope_json, ",
    iso!("expires_at"),
    ", created_by_user_id::text AS created_by_user_id, ",
    iso!("revoked_at"),
    ", ",
    iso!("created_at"),
    ", floor(extract(epoch FROM expires_at) * 1000)::bigint AS expires_ms"
);

/// An `artifacts` row (Node's `Artifact`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub id: String,
    pub slug: String,
    pub workspace_id: String,
    pub created_by_user_id: String,
    pub created_by_agent_id: Option<String>,
    pub title: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub visibility: String,
    pub current_version_id: Option<String>,
    pub network: String,
    pub allowed_embed_origins: Value,
    pub metadata: Value,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
    pub last_viewed_at: Option<String>,
}

/// An `artifact_versions` row (Node's `ArtifactVersion`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactVersion {
    pub id: String,
    pub artifact_id: String,
    pub html_template: String,
    pub js_bundle_sha256: Option<String>,
    pub css: String,
    pub schema_json: String,
    pub change_summary: String,
    pub created_by_user_id: Option<String>,
    pub created_at: String,
}

/// An `artifact_share_links` row (Node's `ArtifactShareLink`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareLink {
    pub id: String,
    pub artifact_id: String,
    pub token_hash: String,
    pub scope_json: Value,
    pub expires_at: String,
    pub created_by_user_id: String,
    pub revoked_at: Option<String>,
    pub created_at: String,
    /// `expiresAt.getTime()`.
    #[serde(skip)]
    pub expires_ms: i64,
}

/// A `jsonb` column read as its text (the workspace builds sqlx without `json`).
fn json_column(r: &PgRow, col: &str) -> std::result::Result<Value, sqlx::Error> {
    let text: String = r.try_get(col)?;
    serde_json::from_str(&text).map_err(|e| sqlx::Error::ColumnDecode {
        index: col.to_owned(),
        source: Box::new(e),
    })
}

impl<'r> FromRow<'r, PgRow> for Artifact {
    fn from_row(r: &'r PgRow) -> std::result::Result<Self, sqlx::Error> {
        Ok(Self {
            id: r.try_get("id")?,
            slug: r.try_get("slug")?,
            workspace_id: r.try_get("workspace_id")?,
            created_by_user_id: r.try_get("created_by_user_id")?,
            created_by_agent_id: r.try_get("created_by_agent_id")?,
            title: r.try_get("title")?,
            kind: r.try_get("type")?,
            visibility: r.try_get("visibility")?,
            current_version_id: r.try_get("current_version_id")?,
            network: r.try_get("network")?,
            allowed_embed_origins: json_column(r, "allowed_embed_origins")?,
            metadata: json_column(r, "metadata")?,
            created_at: r.try_get("created_at")?,
            updated_at: r.try_get("updated_at")?,
            deleted_at: r.try_get("deleted_at")?,
            last_viewed_at: r.try_get("last_viewed_at")?,
        })
    }
}

impl<'r> FromRow<'r, PgRow> for ArtifactVersion {
    fn from_row(r: &'r PgRow) -> std::result::Result<Self, sqlx::Error> {
        Ok(Self {
            id: r.try_get("id")?,
            artifact_id: r.try_get("artifact_id")?,
            html_template: r.try_get("html_template")?,
            js_bundle_sha256: r.try_get("js_bundle_sha256")?,
            css: r.try_get("css")?,
            schema_json: r.try_get("schema_json")?,
            change_summary: r.try_get("change_summary")?,
            created_by_user_id: r.try_get("created_by_user_id")?,
            created_at: r.try_get("created_at")?,
        })
    }
}

impl<'r> FromRow<'r, PgRow> for ShareLink {
    fn from_row(r: &'r PgRow) -> std::result::Result<Self, sqlx::Error> {
        Ok(Self {
            id: r.try_get("id")?,
            artifact_id: r.try_get("artifact_id")?,
            token_hash: r.try_get("token_hash")?,
            scope_json: json_column(r, "scope_json")?,
            expires_at: r.try_get("expires_at")?,
            created_by_user_id: r.try_get("created_by_user_id")?,
            revoked_at: r.try_get("revoked_at")?,
            created_at: r.try_get("created_at")?,
            expires_ms: r.try_get("expires_ms")?,
        })
    }
}

static CREDENTIAL_RES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        crate::js_regex(r"\{\{\s*secret\s*:", true),
        crate::js_regex(r"\$\{\s*vault\s*\.", true),
    ]
});

/// `ToolPolicyRefusalError` message of `assertNoCredentialTemplates`.
pub const CREDENTIAL_REFUSAL: &str = "Vault interpolation is disabled in general tool arguments and persisted content. Policy credential-boundary blocks general interpolation. Use connections__list and connections__request (or connections__git_fetch/git_push) with a configured connection name; MCP credentials belong in operator-configured credentialConnection bindings. If no profile exists, report missing connection configuration rather than invalid credentials; do not put credential values in commands, files, URLs, plans or notes.";

fn holds_template(v: &Value) -> bool {
    let text = |s: &str| CREDENTIAL_RES.iter().any(|r| r.find(s).is_some());
    match v {
        Value::String(s) => text(s),
        Value::Array(a) => a.iter().any(holds_template),
        Value::Object(o) => o.iter().any(|(k, v)| text(k) || holds_template(v)),
        _ => false,
    }
}

/// `assertNoCredentialTemplates` over the strings of a record.
///
/// # Errors
/// [`Error::CredentialTemplate`] when one holds a vault template.
pub fn assert_no_credential_templates<'a>(
    strings: impl IntoIterator<Item = &'a str>,
    json: Option<&Value>,
) -> Result<()> {
    let found = strings.into_iter().any(|s| holds_template(&Value::from(s)))
        || json.is_some_and(holds_template);
    if found {
        Err(Error::CredentialTemplate(CREDENTIAL_REFUSAL))
    } else {
        Ok(())
    }
}

/// `to_timestamp(ms / 1000)`: a client-clock instant, as Node's `new Date()`.
const AT_MS: &str = "to_timestamp($1::double precision / 1000)";

/// `getById`: a live artifact.
///
/// # Errors
/// Database failures.
pub async fn get_by_id(db: &PgPool, id: &str) -> Result<Option<Artifact>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE id = $1::uuid AND deleted_at IS NULL LIMIT 1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?)
}

/// `publicSlugHeldElsewhere`: a live public artifact of another workspace has `slug`.
///
/// # Errors
/// Database failures.
pub async fn public_slug_held_elsewhere(
    db: &PgPool,
    slug: &str,
    workspace_id: &str,
) -> Result<bool> {
    Ok(sqlx::query(
        "SELECT id FROM artifacts WHERE slug = $1 AND visibility = 'public' AND deleted_at IS NULL \
         AND workspace_id <> $2::uuid LIMIT 1",
    )
    .bind(slug)
    .bind(workspace_id)
    .fetch_optional(db)
    .await?
    .is_some())
}

/// `slugsWithBase`: live slugs of a workspace that are `base` or start with `base-`.
///
/// # Errors
/// Database failures.
pub async fn slugs_with_base(db: &PgPool, workspace_id: &str, base: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT slug FROM artifacts WHERE workspace_id = $1::uuid AND deleted_at IS NULL \
         AND (slug = $2 OR slug LIKE $2 || '-%')",
    )
    .bind(workspace_id)
    .bind(base)
    .fetch_all(db)
    .await?)
}

/// `NewArtifactVersion`; `None` columns take the table default.
#[derive(Debug, Clone, Default)]
pub struct NewVersion<'a> {
    pub artifact_id: &'a str,
    pub html_template: &'a str,
    pub css: &'a str,
    pub js_bundle_sha256: Option<&'a str>,
    pub schema_json: Option<&'a str>,
    pub change_summary: &'a str,
    pub created_by_user_id: Option<&'a str>,
}

/// `createVersion`.
///
/// # Errors
/// [`Error::CredentialTemplate`] when a field holds a vault template; database failures.
pub async fn create_version(db: &PgPool, v: &NewVersion<'_>) -> Result<ArtifactVersion> {
    assert_no_credential_templates(
        [v.artifact_id, v.html_template, v.css, v.change_summary]
            .into_iter()
            .chain(v.js_bundle_sha256)
            .chain(v.schema_json)
            .chain(v.created_by_user_id),
        None,
    )?;
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO artifact_versions (artifact_id, html_template, css, js_bundle_sha256, schema_json, \
           change_summary, created_by_user_id) \
         VALUES ($1::uuid, $2, $3, $4, COALESCE($5, '{{}}'), $6, $7::uuid) RETURNING {VERSION_COLUMNS}"
    )))
    .bind(v.artifact_id)
    .bind(v.html_template)
    .bind(v.css)
    .bind(v.js_bundle_sha256)
    .bind(v.schema_json)
    .bind(v.change_summary)
    .bind(v.created_by_user_id)
    .fetch_one(db)
    .await?)
}

/// `getVersion`.
///
/// # Errors
/// Database failures.
pub async fn get_version(db: &PgPool, id: &str) -> Result<Option<ArtifactVersion>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {VERSION_COLUMNS} FROM artifact_versions WHERE id = $1::uuid LIMIT 1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?)
}

/// `setCurrentVersion`: also stamps `updated_at` (client clock, as Node).
///
/// # Errors
/// Database failures.
pub async fn set_current_version(db: &PgPool, id: &str, version_id: &str) -> Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE artifacts SET current_version_id = $3::uuid, updated_at = {AT_MS} WHERE id = $2::uuid"
    )))
    .bind(now_ms())
    .bind(id)
    .bind(version_id)
    .execute(db)
    .await?;
    Ok(())
}

/// `createShareLink`.
///
/// # Errors
/// [`Error::CredentialTemplate`] when the scope holds a vault template; database failures.
pub async fn create_share_link(
    db: &PgPool,
    artifact_id: &str,
    token_hash: &str,
    expires_ms: i64,
    created_by_user_id: &str,
    scope: &Value,
) -> Result<ShareLink> {
    assert_no_credential_templates([artifact_id, token_hash, created_by_user_id], Some(scope))?;
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO artifact_share_links (artifact_id, token_hash, expires_at, created_by_user_id, scope_json) \
         VALUES ($2::uuid, $3, {AT_MS}, $4::uuid, $5::jsonb) RETURNING {SHARE_LINK_COLUMNS}"
    )))
    .bind(expires_ms)
    .bind(artifact_id)
    .bind(token_hash)
    .bind(created_by_user_id)
    .bind(scope.to_string())
    .fetch_one(db)
    .await?)
}

/// `findShareLinkByHash`.
///
/// # Errors
/// Database failures.
pub async fn find_share_link_by_hash(db: &PgPool, token_hash: &str) -> Result<Option<ShareLink>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SHARE_LINK_COLUMNS} FROM artifact_share_links WHERE token_hash = $1 LIMIT 1"
    )))
    .bind(token_hash)
    .fetch_optional(db)
    .await?)
}

/// `getShareLink`.
///
/// # Errors
/// Database failures.
pub async fn get_share_link(db: &PgPool, id: &str) -> Result<Option<ShareLink>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SHARE_LINK_COLUMNS} FROM artifact_share_links WHERE id = $1::uuid LIMIT 1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?)
}

/// `listVersions`: newest first, at most 100.
///
/// # Errors
/// Database failures.
pub async fn list_versions(db: &PgPool, artifact_id: &str) -> Result<Vec<ArtifactVersion>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {VERSION_COLUMNS} FROM artifact_versions WHERE artifact_id = $1::uuid \
         ORDER BY artifact_versions.created_at DESC LIMIT 100"
    )))
    .bind(artifact_id)
    .fetch_all(db)
    .await?)
}

/// `listShareLinks`: newest first.
///
/// # Errors
/// Database failures.
pub async fn list_share_links(db: &PgPool, artifact_id: &str) -> Result<Vec<ShareLink>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SHARE_LINK_COLUMNS} FROM artifact_share_links WHERE artifact_id = $1::uuid \
         ORDER BY artifact_share_links.created_at DESC"
    )))
    .bind(artifact_id)
    .fetch_all(db)
    .await?)
}

/// The row half of `revokeShareLink`: stamp `revoked_at`; the artifact of
/// the revoked link, whose viewers the caller then revokes.
///
/// # Errors
/// Database failures.
pub async fn revoke_share_link(db: &PgPool, id: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE artifact_share_links SET revoked_at = {AT_MS} WHERE id = $2::uuid RETURNING artifact_id::text"
    )))
    .bind(now_ms())
    .bind(id)
    .fetch_optional(db)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_templates_are_refused() {
        assert!(holds_template(&Value::from("x {{ Secret :a}}")));
        assert!(holds_template(&serde_json::json!({"${vault.k}": 1})));
        assert!(!holds_template(&serde_json::json!({"a": ["{{data.x}}"]})));
    }
}
