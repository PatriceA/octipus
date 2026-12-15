//! The chat's slash commands (src/core/commands): the list `GET
//! /api/chat/commands` shows and `handleCommand`'s dispatch of a message.
//!
//! `/help`, `/cancel` and unknown names answer as in Node. The other
//! commands' handlers are not ported: they answer that the command is not
//! available on this backend yet (owners in docs/handoffs/48067d3b.md).

/// `getAllCommands()`: name and description, in registration order.
pub const COMMANDS: [(&str, &str); 15] = [
    ("help", "Show available commands"),
    ("status", "Show running agents and session info"),
    (
        "stop",
        "Stop all running agents in this session and drop your messages queued behind them",
    ),
    ("clear", "Clear conversation context and start fresh"),
    (
        "compact",
        "Summarize older context (/compact [focus instructions])",
    ),
    (
        "model",
        "Switch the rootAgent model for this session. Use `/model <id>` to set, `/model clear` to reset, `/model` to show the current override.",
    ),
    ("models", "List available models"),
    (
        "intake",
        "Start the interactive project intake questionnaire (was /plan)",
    ),
    (
        "plan",
        "Toggle plan mode \u{2014} explore and propose without changing anything (/plan on|off)",
    ),
    ("eval", "Run model evaluation or conformance tests"),
    ("cost", "Show token usage and cost for this session"),
    (
        "capture",
        "Capture a quick note to today's daily note (/capture <text>)",
    ),
    (
        "todo",
        "Add a to-do (/todo call dentist tomorrow 3pm !high #personal)",
    ),
    (
        "docs",
        "Search the bundled Octipus documentation locally (no model required)",
    ),
    (
        "skills",
        "List or select skills: /skills <id or name> always|session|auto [--global]",
    ),
];

/// `handleCommand` for a session without an active multi-step command:
/// the reply to a slash message, `None` for any other message.
// ponytail: no multi-step command state (`context.activeCommand`): none of
// the ported commands sets one.
#[must_use]
pub fn answer(content: &str) -> Option<String> {
    if !content.starts_with('/') {
        return None;
    }
    let cmd = content.split_whitespace().next().unwrap_or(content);
    let name = cmd[1..].to_lowercase();
    if name == "cancel" {
        return Some("Nothing to cancel.".into());
    }
    if !COMMANDS.iter().any(|(n, _)| *n == name) {
        return Some(format!(
            "Unknown command: `{cmd}`. Type `/help` to see available commands."
        ));
    }
    if name == "help" {
        let rows: Vec<String> = COMMANDS
            .iter()
            .map(|(n, d)| format!("| `/{n}` | {d} |"))
            .collect();
        return Some(
            [
                "**Available Commands**\n",
                "| Command | Description |",
                "|---------|-------------|",
                &rows.join("\n"),
                "",
                "Type `/cancel` at any time to abort a multi-step command.",
                "",
                "_Channel-specific: `/link` (link your account), `/start` (greeting)_",
            ]
            .join("\n"),
        );
    }
    Some(format!("`/{name}` is not available on this backend yet."))
}

#[cfg(test)]
mod tests {
    use super::answer;

    #[test]
    fn commands_answer_like_node() {
        assert_eq!(answer("hello"), None);
        assert_eq!(
            answer("/expert Coder").as_deref(),
            Some("Unknown command: `/expert`. Type `/help` to see available commands.")
        );
        assert_eq!(answer("/cancel").as_deref(), Some("Nothing to cancel."));
        assert!(answer("/HELP").is_some_and(|h| h.contains("| `/skills` |")));
    }
}
