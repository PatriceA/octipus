//! Read-only turns (src/security/read-only-turn.ts): a hook turn started by
//! someone else's text may look, not act. The allowance is an allowlist: reads
//! of files, git, GitHub and the knowledge base, and one way out,
//! `send_to_user` to the turn's own owner. Everything else is refused before
//! the permission check. Scope is the session, from the turn's start until it
//! finishes (turns of a session run one at a time, so a queued user turn
//! starts after the mark is gone).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use serde_json::{Map, Value};

use crate::flow_guard::owner_only_delivery;

/// Sessions in a read-only turn, with how many such turns hold the mark.
static ACTIVE: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut HashMap<String, usize>) -> R) -> R {
    f(ACTIVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new))
}

/// `beginReadOnlyTurn`.
pub fn begin(session_id: &str) {
    with(|m| *m.entry(session_id.to_owned()).or_default() += 1);
}

/// `endReadOnlyTurn`: a no-op for a session that holds no mark.
pub fn end(session_id: &str) {
    with(|m| {
        if let Some(n) = m.get_mut(session_id) {
            *n -= 1;
            if *n == 0 {
                m.remove(session_id);
            }
        }
    });
}

/// `isReadOnlyTurn`.
#[must_use]
pub fn is_read_only(session_id: &str) -> bool {
    with(|m| m.contains_key(session_id))
}

/// Tool ids whose `read` / `list` / `search` actions only read.
const READ_TOOL_IDS: [&str; 4] = ["filesystem", "git", "github", "knowledge"];
const READ_ACTIONS: [&str; 3] = ["read", "list", "search"];
/// Vendor CLI tools that only read.
const CLI_READERS: [&str; 5] = ["Read", "Grep", "Glob", "NotebookRead", "LS"];

/// `readOnlyRefusal`: why this call is refused in a read-only turn, or `None`
/// when it may run. `user_id` is the turn's user: `send_to_user` to them is
/// the notify step.
// ponytail: no per-handler `replaySafety: 'read_only'` (Rust handlers do not
// declare one), so only the id/action allowlist reads; add the flag to
// `Handler` to let more reading tools through.
#[must_use]
pub fn refusal(
    session_id: &str,
    user_id: &str,
    tool_id: &str,
    action: &str,
    args: Option<&Map<String, Value>>,
) -> Option<String> {
    if !is_read_only(session_id) {
        return None;
    }
    if owner_only_delivery(user_id, tool_id, action, args) {
        return None;
    }
    let reads = match tool_id.strip_prefix("cli-native:") {
        Some(tool) => CLI_READERS.contains(&tool),
        None => READ_TOOL_IDS.contains(&tool_id) && READ_ACTIONS.contains(&action),
    };
    (!reads).then(|| {
        format!(
            "read-only turn: {tool_id}.{action} is not available. This turn may only read; to propose an action, tell the owner with send_to_user and stop."
        )
    })
}

/// `readOnlyNotifyAllowed`: the notify step needs no approval in a read-only
/// turn (an unattended hook cannot answer the ASK it defaults to).
#[must_use]
pub fn notify_allowed(
    session_id: &str,
    user_id: &str,
    tool_id: &str,
    action: &str,
    args: Option<&Map<String, Value>>,
) -> bool {
    is_read_only(session_id) && owner_only_delivery(user_id, tool_id, action, args)
}

/// What a read-only turn is told (`readOnlyTurnInstructions`).
#[must_use]
pub fn instructions(user_id: &str) -> String {
    format!(
        "READ-ONLY TURN. This turn was started by an external event. You may read files, git history, issues, \
pull requests, check logs and the knowledge base. You cannot edit, run commands, fetch web pages, post, push or \
delegate: those calls are refused. Decide whether the owner needs to act. If they do, tell them once with \
`send_to_user` (user_id `{user_id}`): what happened, why it matters, and the action you propose. If nothing \
needs them, do not message them; end with a one-line note of what you checked."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn allowlist_only_while_marked() {
        let s = "ro-test-session";
        assert!(refusal(s, "u1", "shell", "execute", None).is_none());
        begin(s);
        assert!(refusal(s, "u1", "filesystem", "read", None).is_none());
        assert!(refusal(s, "u1", "filesystem", "write", None).is_some());
        assert!(refusal(s, "u1", "agent", "spawn_child", None).is_some());
        assert!(refusal(s, "u1", "cli-native:Read", "Read", None).is_none());
        assert!(refusal(s, "u1", "cli-native:Bash", "Bash", None).is_some());
        let own = json!({ "user_id": "u1" });
        let other = json!({ "user_id": "u2" });
        assert!(refusal(s, "u1", "messaging", "send_to_user", own.as_object()).is_none());
        assert!(notify_allowed(
            s,
            "u1",
            "messaging",
            "send_to_user",
            own.as_object()
        ));
        assert!(refusal(s, "u1", "messaging", "send_to_user", other.as_object()).is_some());
        end(s);
        assert!(refusal(s, "u1", "filesystem", "write", None).is_none());
        end(s); // no mark held: no underflow
    }
}
