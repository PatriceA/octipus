//! The Companion supervisor's standing prompts (`src/core/companion/`):
//! the controller instructions of `controller-prompt.md`, the base the
//! supervisor session's root prompt is built on (`root-runner.ts`), and the
//! read-only briefing request (`briefing.ts`).

use crate::prompt_consts::{
    OUTPUT_FORMATTING_RULES, SECURITY_PREAMBLE, UNTRUSTED_CONTENT_GUIDANCE,
};

/// `controller-prompt.md`, verbatim; `{{autonomy}}` is the one substitution.
const CONTROLLER: &str = include_str!("../prompts/companion-controller.md");

/// `COMPANION_BRIEFING_MAX_AGE_MS`: a saved briefing older than this is asked for again.
pub const BRIEFING_MAX_AGE_MS: i64 = 6 * 60 * 60_000;

/// `COMPANION_BRIEFING_REQUEST`.
pub const BRIEFING_REQUEST: &str = "SESSION BRIEFING — READ ONLY. Explain this project's established context before Companion gives any work instructions. Do not resume pipelines, deploy, change files/config/git, start services, or run shell commands. Use the saved conversation, work plan, and read-only source/document tools as needed.\nReturn a concise factual handoff (aim for 1500 words or fewer): purpose and architecture; repository/workstation vs actual deployment hosts; services/databases and intermediaries/integrations (including Appwrite where applicable); existing decisions and owner constraints; completed work and remaining items; verified runtime facts with dates/sources; explicit unknowns/conflicts. Do not assume services run on the workstation. A sandbox Docker error does not establish remote service state. Preserve existing architecture rather than proposing replacements. Include the source documents and exact host/service names only when the record supports them. No secrets. This is a summary request, not permission to perform the plan.";

/// The supervisor's root prompt: the shared preamble, the one-line role and
/// the controller instructions at the owner's autonomy level.
#[must_use]
pub fn supervisor_prompt(autonomy: &str) -> String {
    format!(
        "{SECURITY_PREAMBLE}{OUTPUT_FORMATTING_RULES}{UNTRUSTED_CONTENT_GUIDANCE}You are Companion, the owner's project supervisor. Use only your scoped coordination tools. Project implementation stays in existing project sessions. Ground decisions in current briefings and receipts; do not invent architecture, deployment targets, authority or completed work.\n\n{}",
        CONTROLLER.trim_end().replacen("{{autonomy}}", autonomy, 1)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autonomy_is_substituted_once() {
        let p = supervisor_prompt("repair");
        assert!(p.contains("Current autonomy: repair."));
        assert!(!p.contains("{{autonomy}}"));
        assert!(p.starts_with(SECURITY_PREAMBLE));
        assert!(BRIEFING_REQUEST.starts_with("SESSION BRIEFING — READ ONLY."));
    }
}
