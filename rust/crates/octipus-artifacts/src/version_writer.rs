//! `src/core/artifacts/version-writer.ts`: writing an artifact version, the
//! one path for the agent tool and the REST API (create, edit, restore).
//!
//! A template's inline `<script>` and `on*=` handlers cannot run under the
//! embed CSP, so they are lifted into one source that is built to the
//! version's `bundle.js`. Building (esbuild in Node) is not ported: the
//! writer returns the source in [`Written::build_source`] and the caller
//! builds it, adding Node's warning when the build fails. Carrying an
//! existing bundle forward is a file copy and is done here.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regress::Regex;
use sqlx::PgPool;

use crate::Result;
use crate::render::extract_interactive_script;
use crate::repository::{ArtifactVersion, NewVersion, create_version, set_current_version};

/// `schemaJson` of a version an agent refresh wrote; a restore never keeps it.
pub const REFRESH_VERSION_MARKER: &str = r#"{"origin":"agent-refresh"}"#;

#[allow(clippy::expect_used)] // fixed pattern, compiled by the tests
static BOUND_HANDLER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\sdata-octi-h\s*=").expect("bound handler pattern"));

/// `bundleFilePath`: `<root>/<artifact>/<version>/bundle.js`.
#[must_use]
pub fn bundle_file_path(root: &Path, artifact_id: &str, version_id: &str) -> PathBuf {
    root.join(artifact_id).join(version_id).join("bundle.js")
}

/// `copyBundle`: carry a version's bundle to another version. False when
/// there was nothing to copy (or the copy failed), as in Node.
#[must_use]
pub fn copy_bundle(root: &Path, artifact_id: &str, from: &str, to: &str) -> bool {
    let dest = bundle_file_path(root, artifact_id, to);
    let copy = || -> std::io::Result<u64> {
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::copy(bundle_file_path(root, artifact_id, from), &dest)
    };
    copy().is_ok()
}

/// `writeVersion`'s input.
#[derive(Debug, Clone)]
pub struct WriteVersion<'a> {
    pub artifact_id: &'a str,
    pub template: &'a str,
    pub css: &'a str,
    pub change_summary: &'a str,
    pub user_id: &'a str,
    /// Current version, whose bundle may need to follow the template forward.
    pub previous_version_id: Option<&'a str>,
    /// False when `template` was defaulted from the stored version, not supplied.
    pub template_provided: bool,
    /// Script to bundle after the template's own (a saved interactive answer's).
    pub script: Option<&'a str>,
}

/// `writeVersion`'s result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub version_id: String,
    pub warnings: Vec<String>,
    /// JS for the caller to build to this version's `bundle.js`; `None` when
    /// the page has none of its own.
    pub build_source: Option<String>,
}

/// The warning Node adds when the bundle does not build.
#[must_use]
pub fn build_failed_warning(message: &str) -> String {
    format!(
        "The page's JavaScript did not build, so it will render without behaviour: {message}. Fix the script and save the page again."
    )
}

/// `writeVersion`: a new current version with the template's JS lifted out.
/// With no JS of its own, the previous bundle is copied forward when only the
/// CSS changed or the stored template (with `data-octi-h` markers) came back.
///
/// # Errors
/// Database failures, or a vault template in the version.
pub async fn write_version(
    db: &PgPool,
    bundles_root: &Path,
    w: &WriteVersion<'_>,
) -> Result<Written> {
    let extracted = extract_interactive_script(w.template);
    let source = [extracted.source.as_str(), w.script.unwrap_or("")]
        .into_iter()
        .filter(|s| !octipus_models::js::trim(s).is_empty())
        .collect::<Vec<_>>()
        .join("\n;\n");

    let version = create_version(
        db,
        &NewVersion {
            artifact_id: w.artifact_id,
            html_template: &extracted.template,
            css: w.css,
            change_summary: w.change_summary,
            created_by_user_id: Some(w.user_id),
            ..NewVersion::default()
        },
    )
    .await?;
    set_current_version(db, w.artifact_id, &version.id).await?;

    if !source.is_empty() {
        return Ok(Written {
            version_id: version.id,
            warnings: extracted.warnings,
            build_source: Some(source),
        });
    }
    if let Some(prev) = w.previous_version_id.filter(|p| !p.is_empty())
        && (!w.template_provided || BOUND_HANDLER_RE.find(&extracted.template).is_some())
    {
        let _ = copy_bundle(bundles_root, w.artifact_id, prev, &version.id);
    }
    Ok(Written {
        version_id: version.id,
        warnings: extracted.warnings,
        build_source: None,
    })
}

/// `restoreVersion`: a new current version with `target`'s template, CSS
/// and bundle (copied: bundles are per version). A refresh marker becomes
/// `{}`, since a restore is the owner's save.
///
/// # Errors
/// Database failures, or a vault template in the version.
pub async fn restore_version(
    db: &PgPool,
    bundles_root: &Path,
    artifact_id: &str,
    target: &ArtifactVersion,
    user_id: &str,
) -> Result<String> {
    let schema = if target.schema_json == REFRESH_VERSION_MARKER {
        "{}"
    } else {
        &target.schema_json
    };
    let summary = format!("restore from {}", target.id);
    let version = create_version(
        db,
        &NewVersion {
            artifact_id,
            html_template: &target.html_template,
            css: &target.css,
            js_bundle_sha256: target.js_bundle_sha256.as_deref(),
            schema_json: Some(schema),
            change_summary: &summary,
            created_by_user_id: Some(user_id),
        },
    )
    .await?;
    set_current_version(db, artifact_id, &version.id).await?;
    let _ = copy_bundle(bundles_root, artifact_id, &target.id, &version.id);
    Ok(version.id)
}
