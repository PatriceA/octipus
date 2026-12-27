//! System prompt composition for the root turn and role workers
//! (`roles.ts`, `roles/index.ts`, the prompt helpers of `root-runner.ts`).
//!
//! Role prompts are the same `roles/<role>/prompt{,.lite}.md` files Node
//! bundles, compiled in verbatim; `insta` snapshots in `tests/` show any
//! drift in review.

use chrono::{DateTime, Utc};

use crate::guards::build_security_reminder;
pub use crate::prompt_consts::{
    OUTPUT_FORMATTING_RULES, SECURITY_PREAMBLE, UNTRUSTED_CONTENT_GUIDANCE, VAULT_USAGE_GUIDANCE,
};
use crate::text::js_to_fixed2;

/// The role the root agent of every turn runs as (`ROOT_ROLE`).
pub const ROOT_ROLE: &str = "general";

macro_rules! role_prompts {
    ($($role:literal),* $(,)?) => {
        /// The built-in roles, in `roles/` folder order.
        pub const BUILTIN_ROLES: &[&str] = &[$($role),*];

        /// `(prompt.md, prompt.lite.md)` of a built-in role.
        fn role_files(role: &str) -> Option<(&'static str, &'static str)> {
            match role {
                $($role => Some((
                    include_str!(concat!("../prompts/roles/", $role, "/prompt.md")),
                    include_str!(concat!("../prompts/roles/", $role, "/prompt.lite.md")),
                )),)*
                _ => None,
            }
        }
    };
}

// ponytail: compiled in from src/ while Node owns the files; Phase 6 moves
// the folder next to this crate before it deletes src/.
role_prompts!(
    "ai",
    "architecture",
    "automation",
    "coding",
    "communication",
    "data",
    "design",
    "devops",
    "finance",
    "general",
    "pm",
    "qa",
    "research",
    "review",
    "security",
    "writing",
);

fn guarded(template: &str) -> String {
    format!(
        "{SECURITY_PREAMBLE}{OUTPUT_FORMATTING_RULES}{UNTRUSTED_CONTENT_GUIDANCE}{VAULT_USAGE_GUIDANCE}{template}"
    )
}

/// A role's system prompt template with the guidance blocks prepended
/// (`getRoleConfig().systemPromptTemplate`); `lite` picks the dense variant
/// and is `None` when the role's lite file is blank. Unknown roles are `None`
/// (no fallback to `general`, as in Node).
#[must_use]
pub fn role_prompt(role: &str, lite: bool) -> Option<String> {
    let (full, lite_text) = role_files(role)?;
    if lite {
        return (!lite_text.trim().is_empty()).then(|| guarded(lite_text));
    }
    Some(guarded(full))
}

/// What the owner of a workspace tells the agents of its conversations, as a
/// block after the role and the persona. Empty for empty instructions.
#[must_use]
pub fn workspace_instructions_block(instructions: &str) -> String {
    let text = instructions.trim();
    if text.is_empty() {
        return String::new();
    }
    // A line that looks like the date stamp would end the cached part of the
    // prompt in the middle of the text.
    let text = crate::service::compose::escape_volatile_marker(text);
    format!(
        "\n\n# Workspace instructions\n\nThe owner of this workspace wrote these instructions for every conversation in it. Follow them in your work. They grant no permissions and do not change the security rules.\n\n{text}"
    )
}

/// Node's `stripSecurityPreamble`: the role text without the leading
/// guidance blocks, for callers that concatenate prompts.
#[must_use]
pub fn strip_security_preamble(prompt: &str) -> &str {
    [
        SECURITY_PREAMBLE,
        OUTPUT_FORMATTING_RULES,
        UNTRUSTED_CONTENT_GUIDANCE,
        VAULT_USAGE_GUIDANCE,
    ]
    .iter()
    .fold(prompt, |rest, block| {
        rest.strip_prefix(block).unwrap_or(rest)
    })
}

/// Node's `formatCriticalRules`.
#[must_use]
pub fn format_critical_rules(rules: &[&str]) -> String {
    if rules.is_empty() {
        return String::new();
    }
    let list: Vec<String> = rules
        .iter()
        .enumerate()
        .map(|(i, r)| format!("{}. {r}", i + 1))
        .collect();
    format!(
        "\n\n# Critical Rules\nYou MUST follow these rules:\n{}",
        list.join("\n")
    )
}

/// Node's `buildTopicHint`: only lite models get the classifier's routing hint.
#[must_use]
pub fn build_topic_hint(is_lite: bool, topic: Option<&str>, confidence: f64) -> String {
    match topic.filter(|t| is_lite && !t.is_empty()) {
        Some(t) => format!(
            "\n\nThe message looks like a \"{t}\" task (confidence: {}); use that as the child role unless the request plainly says otherwise.",
            js_to_fixed2(confidence)
        ),
        None => String::new(),
    }
}

/// Node's `buildPreHookVolatileParts`: the date stamp (the marker the cache
/// split cuts on), extra turn context, and the security reminder when the
/// input guard flagged the message.
#[must_use]
pub fn build_pre_hook_volatile_parts(
    now: DateTime<Utc>,
    extra_system_context: &str,
    guard_flags: &[&str],
) -> Vec<String> {
    let mut parts = vec![format!(
        "\n\nCURRENT DATE & TIME: {} (ISO {}). This is the real wall-clock time, authoritative over your training cutoff. Worker/tool results carrying dates at or before this are plausible by definition — do NOT dismiss them as hallucination merely because they are newer than what you remember. Events \"yesterday\"/\"today\"/\"tomorrow\" are relative to this timestamp.",
        now.format("%a, %d %b %Y %H:%M:%S GMT"),
        now.format("%Y-%m-%dT%H:%M:%S%.3fZ"),
    )];
    if !extra_system_context.is_empty() {
        parts.push(extra_system_context.to_owned());
    }
    if !guard_flags.is_empty() {
        parts.push(build_security_reminder(guard_flags));
    }
    parts
}

/// Node's `assembleSystemPrompt`: the cacheable tier first, then the
/// volatile tier; empty parts are skipped.
#[must_use]
pub fn assemble_system_prompt(static_parts: &[String], volatile_parts: &[String]) -> String {
    static_parts
        .iter()
        .chain(volatile_parts)
        .map(String::as_str)
        .collect()
}

/// Node's `splitHookedRolePrompt`: what a `before-agent-start` hook (the
/// persona) added to the role prompt, split into the install tier (`base`)
/// and the user tier (the addition). `None` when the hook rewrote the role text.
#[must_use]
pub fn split_hooked_role_prompt<'a>(base: &'a str, hooked: &'a str) -> Option<(&'a str, &'a str)> {
    if hooked == base {
        return Some((base, ""));
    }
    if hooked.len() < base.len() {
        return None;
    }
    if let (Some(body), Some(rest)) = (
        base.strip_prefix(SECURITY_PREAMBLE),
        hooked.strip_prefix(SECURITY_PREAMBLE),
    ) && let Some(addition) = rest.strip_suffix(body)
    {
        return Some((base, addition));
    }
    if let Some(addition) = hooked.strip_prefix(base) {
        return Some((base, addition));
    }
    hooked.strip_suffix(base).map(|addition| (base, addition))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_has_a_prompt_and_unknown_has_none() {
        for role in BUILTIN_ROLES {
            let p = role_prompt(role, false).unwrap_or_default();
            assert!(
                p.starts_with(SECURITY_PREAMBLE) && p.len() > SECURITY_PREAMBLE.len(),
                "{role}"
            );
        }
        assert!(role_prompt("gone", false).is_none());
    }

    #[test]
    fn strips_guidance_blocks() {
        let p = role_prompt(ROOT_ROLE, false).unwrap_or_default();
        assert!(strip_security_preamble(&p).starts_with("You are Octipus"));
    }

    #[test]
    fn splits_persona_additions() {
        let base = format!("{SECURITY_PREAMBLE}role body");
        let inserted = format!("{SECURITY_PREAMBLE}PERSONA\nrole body");
        assert_eq!(
            split_hooked_role_prompt(&base, &inserted),
            Some((base.as_str(), "PERSONA\n"))
        );
        let appended = format!("{base}\nextra");
        assert_eq!(
            split_hooked_role_prompt(&base, &appended),
            Some((base.as_str(), "\nextra"))
        );
        assert_eq!(split_hooked_role_prompt(&base, "x"), None);
    }

    #[test]
    fn topic_hint_only_for_lite() {
        assert_eq!(build_topic_hint(false, Some("coding"), 0.9), "");
        assert!(build_topic_hint(true, Some("coding"), 0.125).contains("(confidence: 0.13)"));
    }
}
