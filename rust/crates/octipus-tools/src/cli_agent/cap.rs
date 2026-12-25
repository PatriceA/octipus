//! The most a vendor CLI's own tools may do, when the operator's policy file
//! caps it (docs/POLICY.md). Antigravity, Copilot, Grok Build and Muse Code
//! have no tools of their own in an Octipus run, so there is nothing to cap for them.

use std::sync::OnceLock;

use serde::Deserialize;

use super::args::{
    CliSettings, resolve_claude_permission_mode, resolve_codex_sandbox_mode,
    split_claude_disallowed_tools, validate_scoped_extra_args,
};
use super::vendors::resolve_vibe_mode;

/// A cap, named as the shared permission levels of a model row. `full` is no
/// cap, so it is not one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModeCap {
    Safe,
    Workspace,
}

impl ModeCap {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Workspace => "workspace",
        }
    }
}

static CAP: OnceLock<ModeCap> = OnceLock::new();

/// Caps every launch of this process from here on. Only the first call counts.
pub fn install(cap: ModeCap) {
    let _ = CAP.set(cap);
}

pub(crate) fn current() -> Option<ModeCap> {
    CAP.get().copied()
}

/// `settings` held to `cap`: a mode above it becomes the cap, and nothing of
/// the row may approve tools past the mode.
pub(crate) fn lower(
    adapter: &str,
    settings: &CliSettings,
    cap: ModeCap,
) -> Result<CliSettings, String> {
    use ModeCap::{Safe, Workspace};

    let mode = settings.permission_mode.as_deref();
    // `None`: a mode above every cap.
    let level = match adapter {
        "Claude Code" => match resolve_claude_permission_mode(mode)?.as_str() {
            "default" | "manual" | "dontAsk" | "plan" => Some(Safe),
            "acceptEdits" => Some(Workspace),
            _ => None,
        },
        "Codex CLI" => match resolve_codex_sandbox_mode(mode)?.as_str() {
            "read-only" => Some(Safe),
            "workspace-write" => Some(Workspace),
            _ => None,
        },
        "Mistral Vibe" => match resolve_vibe_mode(mode)? {
            "plan" | "default" => Some(Safe),
            "accept-edits" => Some(Workspace),
            _ => None,
        },
        _ => return Ok(settings.clone()),
    };
    let mut lowered = settings.clone();
    lowered.capped = true;
    if level.is_none_or(|level| level > cap) {
        tracing::info!(
            adapter,
            cap = cap.name(),
            "Permission mode lowered by the policy file"
        );
        lowered.permission_mode = Some(cap.name().to_owned());
    }
    let extra = settings.extra_args.as_deref().unwrap_or_default();
    if adapter == "Claude Code" {
        lowered.allowed_tools = None;
        validate_scoped_extra_args(adapter, &split_claude_disallowed_tools(extra).1)?;
    } else {
        validate_scoped_extra_args(adapter, extra)?;
    }
    Ok(lowered)
}
