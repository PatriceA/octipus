//! Oversized tool output is saved to the agent's workspace and the model gets
//! a head, a tail, the size and the path (`spillToolOutput` and `previewFor`
//! of src/core/tool-output-spill.ts); an oversized MCP result is replaced by
//! a JSON envelope instead (`spillMcpResult`, `mcpEnvelope`). Outside content
//! is saved and previewed inside the untrusted envelope, with our notice
//! spliced outside it.
//!
//! Not here: sessions whose content storage is off (`contentStorageOffFor`:
//! spaces on another install, which the Rust executor refuses anyway),
//! `mcpResultLimit` and `readSpill` (`mcp_read_result`), which belong to the
//! MCP client bridge.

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

fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, n)` in UTF-16 units (a split surrogate pair becomes U+FFFD).
fn js_head(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// `previewFor`: head, our notice, tail; an untrusted envelope the cut runs
/// through is closed before the notice and reopened after it.
#[must_use]
pub fn preview_for(text: &str, rel_path: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let head = &units[..HEAD_CHARS.min(units.len())];
    let tail = &units[units.len().saturating_sub(TAIL_CHARS)..];
    let omitted = units.len() - head.len() - tail.len();
    octipus_agent::splice_notice(
        &String::from_utf16_lossy(head),
        &format!(
            "\n\n[... {omitted} of {} characters omitted. The FULL output is saved at {rel_path} — read or grep that file instead of re-running the command ...]\n\n",
            units.len()
        ),
        &String::from_utf16_lossy(tail),
    )
}

/// `spillToolOutput` with the default threshold: `None` when `text` is short
/// enough, or when it could not be saved (the caller then truncates). With
/// `untrusted_source`, the saved file and the preview carry the envelope.
#[must_use]
pub fn spill_tool_output(
    text: &str,
    tool_call_id: &str,
    fs: &WorkspaceFs,
    untrusted_source: Option<&str>,
) -> Option<String> {
    if js_len(text) <= THRESHOLD {
        return None;
    }
    // Node tests the source for truthiness: an empty one means none.
    let untrusted_source = untrusted_source.filter(|s| !s.is_empty());
    let saved = untrusted_source.map_or_else(
        || text.to_owned(),
        |s| octipus_agent::wrap_untrusted(s, text),
    );
    match save(&saved, &safe_id(tool_call_id), fs) {
        Ok(path) => Some(preview_for(&saved, &path)),
        Err(err) => {
            tracing::warn!(%err, tool_call_id, "Could not save oversized tool output — falling back to truncation");
            None
        }
    }
}

/// `DEFAULT_MCP_MAX_RESULT_CHARS`.
pub const DEFAULT_MCP_MAX_RESULT_CHARS: usize = 65_536;
/// `READ_RESULT_TOOL`.
pub const READ_RESULT_TOOL: &str = "mcp_read_result";
/// `MAX_READ_CHARS`.
pub const MAX_READ_CHARS: usize = 60_000;

/// `mcpEnvelope`: valid JSON standing in for an MCP result over `limit`
/// (UTF-16 units): size, spill location (`Ok((id, path))`) or the save error,
/// the read hint, then as much of the data's start as fits. With
/// `untrusted_source` the start goes in an untrusted envelope followed by the
/// JSON fields, so our hint stays outside the block.
#[must_use]
pub fn mcp_envelope(
    text: &str,
    limit: usize,
    spill: Result<(&str, &str), &str>,
    untrusted_source: Option<&str>,
) -> String {
    // Node tests the source for truthiness: an empty one means none.
    let untrusted_source = untrusted_source.filter(|s| !s.is_empty());
    let mut meta = serde_json::Map::new();
    meta.insert("truncated".into(), true.into());
    meta.insert("totalChars".into(), js_len(text).into());
    meta.insert("totalBytes".into(), text.len().into());
    match spill {
        Ok((id, path)) => {
            meta.insert("spillId".into(), id.into());
            meta.insert("spillPath".into(), path.into());
            meta.insert("hint".into(), format!("Exact full result saved. Read it with {READ_RESULT_TOOL}({{\"id\":\"{id}\",\"offset\":0,\"length\":{MAX_READ_CHARS}}}) and continue from nextOffset until done; or call the tool again with a smaller page.").into());
        }
        Err(error) => {
            meta.insert("spillError".into(), error.into());
            meta.insert(
                "hint".into(),
                "Full result could not be saved; call the tool again with a smaller page.".into(),
            );
        }
    }
    let fields = serde_json::Value::Object(meta.clone()).to_string();
    let reserve = if untrusted_source.is_some() { 1 } else { 32 };
    let mut head = limit.saturating_sub(js_len(&fields) + reserve);
    // Escaping (or the envelope) can grow the head: shrink by the overshoot.
    loop {
        let h = js_head(text, head);
        let out = if let Some(source) = untrusted_source {
            format!("{}\n{fields}", octipus_agent::wrap_untrusted(source, &h))
        } else {
            meta.insert("head".into(), h.into());
            serde_json::Value::Object(meta.clone()).to_string()
        };
        let len = js_len(&out);
        if len <= limit || head == 0 {
            return out;
        }
        head = head.saturating_sub(len - limit);
    }
}

/// `spillMcpResult`: the envelope for an MCP result over `limit`, or `None`
/// when it fits. The save is best effort; on failure the envelope says so.
#[must_use]
pub fn spill_mcp_result(
    text: &str,
    tool_call_id: &str,
    fs: Option<&WorkspaceFs>,
    limit: usize,
    untrusted_source: Option<&str>,
) -> Option<String> {
    if js_len(text) <= limit {
        return None;
    }
    // Node tests the source for truthiness: an empty one means none.
    let untrusted_source = untrusted_source.filter(|s| !s.is_empty());
    let saved = untrusted_source.map_or_else(
        || text.to_owned(),
        |s| octipus_agent::wrap_untrusted(s, text),
    );
    let id = safe_id(tool_call_id);
    let result = fs
        .ok_or_else(|| std::io::Error::other("no agent context to save the output for"))
        .and_then(|fs| save(&saved, &id, fs));
    Some(match result {
        Ok(path) => mcp_envelope(text, limit, Ok((&id, &path)), untrusted_source),
        Err(err) => {
            tracing::warn!(%err, tool_call_id, "Could not save oversized MCP result");
            mcp_envelope(text, limit, Err(&err.to_string()), untrusted_source)
        }
    })
}

/// `saveSpill`: the text byte for byte, owner-only, under [`SPILL_DIR`].
fn save(text: &str, id: &str, fs: &WorkspaceFs) -> std::io::Result<String> {
    let (_, abs) = fs
        .kept(&format!("{SPILL_DIR}/{id}.txt"))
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
