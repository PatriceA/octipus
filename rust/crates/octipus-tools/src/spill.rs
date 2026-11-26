//! Oversized tool output is saved to the agent's workspace and the model gets
//! a head, a tail, the size and the path (`spillToolOutput` and `previewFor`
//! of src/core/tool-output-spill.ts).
//!
//! Not here: the untrusted envelope (no wave-1 group returns outside
//! content; it arrives with the first group that does), MCP result envelopes
//! (`spillMcpResult`) and sessions whose content storage is off (spaces on
//! another install).

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::paths::dirname;
use crate::workspace_fs::WorkspaceFs;

/// `SPILL_DIR`, relative to the agent's workspace root.
pub const SPILL_DIR: &str = ".octipus/tool-output";
/// `DEFAULT_MAX_LENGTH` of src/utils/sanitize.ts: the spill threshold.
pub const THRESHOLD: usize = 50_000;
const TAIL_CHARS: usize = 1000;
const HEAD_CHARS: usize = THRESHOLD - TAIL_CHARS - 500;

static ANONYMOUS: AtomicU64 = AtomicU64::new(0);

/// `safeId`: a filename-safe call id, or a fresh `tool-output-<n>`.
fn safe_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        format!(
            "tool-output-{}",
            ANONYMOUS.fetch_add(1, Ordering::Relaxed) + 1
        )
    } else {
        cleaned
    }
}

/// `previewFor` for text outside any envelope.
// ponytail: Node's `spliceNotice` closes an untrusted envelope the cut runs
// through; tool text containing the literal envelope tag is cut plainly here.
// Port `spliceNotice` with the envelope.
#[must_use]
pub fn preview_for(text: &str, rel_path: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let head = &units[..HEAD_CHARS.min(units.len())];
    let tail = &units[units.len().saturating_sub(TAIL_CHARS)..];
    let omitted = units.len() - head.len() - tail.len();
    format!(
        "{}\n\n[... {omitted} of {} characters omitted. The FULL output is saved at {rel_path} — read or grep that file instead of re-running the command ...]\n\n{}",
        String::from_utf16_lossy(head),
        units.len(),
        String::from_utf16_lossy(tail)
    )
}

/// `spillToolOutput` with the default threshold: `None` when `text` is short
/// enough, or when it could not be saved (the caller then truncates).
#[must_use]
pub fn spill_tool_output(text: &str, tool_call_id: &str, fs: &WorkspaceFs) -> Option<String> {
    if text.encode_utf16().count() <= THRESHOLD {
        return None;
    }
    match save(text, tool_call_id, fs) {
        Ok(path) => Some(preview_for(text, &path)),
        Err(err) => {
            tracing::warn!(%err, tool_call_id, "Could not save oversized tool output — falling back to truncation");
            None
        }
    }
}

/// `saveSpill`: the text byte for byte, owner-only, under [`SPILL_DIR`].
fn save(text: &str, tool_call_id: &str, fs: &WorkspaceFs) -> std::io::Result<String> {
    let abs = fs
        .resolve(&format!("{SPILL_DIR}/{}.txt", safe_id(tool_call_id)))
        .map_err(|_| std::io::Error::other("outside the workspace"))?;
    let dir = dirname(&abs);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&abs)?;
    file.write_all(text.as_bytes())?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&abs, fs::Permissions::from_mode(0o600))?;
    Ok(abs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_keeps_head_tail_and_size() {
        let text = format!("{}{}", "a".repeat(60_000), "z".repeat(1000));
        let p = preview_for(&text, "/w/x.txt");
        assert!(p.starts_with(&"a".repeat(HEAD_CHARS)));
        assert!(p.ends_with(&format!("\n\n{}", "z".repeat(1000))));
        assert!(p.contains(
            "[... 11500 of 61000 characters omitted. The FULL output is saved at /w/x.txt"
        ));
        assert_eq!(safe_id("call/../1"), "call1");
        assert!(safe_id("../").starts_with("tool-output-"));
    }
}
