//! `keepToolImage` (src/core/media/tool-media.ts): an image a tool made (a
//! screenshot) kept in the agent's workspace, with the model-ready copy to
//! show after the result under `__showModel`.

use std::io::Write as _;

use octipus_models::images::sniff_image_type;
use octipus_models::media::{MEDIA_CACHE_DIR, MediaError, MediaRef, normalize_image_bytes};

use crate::{ToolContext, ToolError, WorkspaceConfig, WorkspaceFs};

/// The result key the executor shows the model images under (`TOOL_MEDIA_KEY`).
pub const TOOL_MEDIA_KEY: &str = "__showModel";

/// The key a plain-text result that also shows images is wrapped under.
pub const TOOL_TEXT_KEY: &str = "__toolText";

/// The workspace path and model-ready copy of `bytes`, or `None` where there
/// is nowhere private to keep it (a space, or no workspace): the caller then
/// answers as before.
///
/// # Errors
/// Writing the file or normalizing the image failed.
pub fn keep_tool_image(
    config: &WorkspaceConfig,
    ctx: &ToolContext,
    bytes: &[u8],
    kind: &str,
) -> Result<Option<(String, MediaRef)>, ToolError> {
    // In a space the workspace is every member's: a member's screenshot is not filed there.
    if ctx.in_space {
        return Ok(None);
    }
    let Ok(fs) = WorkspaceFs::for_agent(config, ctx) else {
        return Ok(None);
    };
    let failed = |e: std::io::Error| ToolError::Failed(e.to_string());
    fs.ensure_root().map_err(failed)?;
    let ext = if sniff_image_type(bytes) == Some("image/jpeg") {
        "jpg"
    } else {
        "png"
    };
    let path = format!(".octipus/media/{kind}/{}.{ext}", uuid::Uuid::new_v4());
    let (path, target) = fs
        .kept(&path)
        .map_err(|_| ToolError::Failed(fs.refusal_message(&path)))?;
    if let Some(dir) = std::path::Path::new(&target).parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(failed)?;
    let (_, cache) = fs
        .kept(MEDIA_CACHE_DIR)
        .map_err(|_| ToolError::Failed(fs.refusal_message(MEDIA_CACHE_DIR)))?;
    let media = normalize_image_bytes(bytes, &cache).map_err(|e| match e {
        MediaError::Refused(m) | MediaError::Failed(m) => ToolError::Failed(m),
    })?;
    Ok(Some((path, media)))
}
