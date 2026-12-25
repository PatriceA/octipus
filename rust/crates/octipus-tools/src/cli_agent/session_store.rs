//! Vendor CLI session reuse (src/core/cli-session-store.ts): store keys, the
//! run fingerprint, the stored-record check and the in-process claims that
//! keep two live children off one vendor conversation. The records live in
//! `sessions.context.cliSessions`; the worker reads and writes them through
//! its host.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{LazyLock, Mutex, PoisonError};

use octipus_models::js::stringify;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const OWNER_SEPARATOR: &str = "@@";
const CHILD_KEY_SEPARATOR: &str = "::";

/// `CLI_RESUME`: adapters that resume, and whether Octipus mints the id.
#[must_use]
pub fn resume_style(adapter: &str) -> Option<ResumeStyle> {
    match adapter {
        "Claude Code" | "Muse Code" | "Grok Build" => Some(ResumeStyle::CallerMinted),
        "Codex CLI" | "Antigravity" | "Copilot" => Some(ResumeStyle::Captured),
        _ => None,
    }
}

/// `CLI_RESUME[adapter].style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeStyle {
    /// Octipus mints the id and declares it on the first run.
    CallerMinted,
    /// The vendor announces its own id in the stream.
    Captured,
}

/// `rootCliSessionKey`.
#[must_use]
pub fn root_cli_session_key(adapter: &str, credential_owner: Option<&str>) -> String {
    credential_owner.map_or_else(
        || adapter.to_owned(),
        |o| format!("{adapter}{OWNER_SEPARATOR}{o}"),
    )
}

/// `ownedResumeKey`.
#[must_use]
pub fn owned_resume_key(resume_key: &str, credential_owner: Option<&str>) -> String {
    root_cli_session_key(resume_key, credential_owner)
}

/// `childCliSessionKey`.
#[must_use]
pub fn child_cli_session_key(adapter: &str, resume_key: &str) -> String {
    format!("{adapter}{CHILD_KEY_SEPARATOR}{resume_key}")
}

/// `fingerprintRun`: 16 hex characters of SHA-256 over the four fields.
#[must_use]
pub fn fingerprint_run(
    model: &str,
    working_directory: &str,
    provider_identity: &str,
    instructions: &str,
) -> String {
    let material = stringify(&json!([
        model,
        working_directory,
        provider_identity,
        instructions
    ]));
    let digest = Sha256::digest(material.as_bytes());
    let hex = digest.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    hex[..16].to_owned()
}

/// `sessionGeneration`.
#[must_use]
pub fn session_generation(context: &Value) -> String {
    context
        .get("conversationGeneration")
        .filter(|v| !v.is_null())
        .or_else(|| context.get("clearedAt"))
        .filter(|v| !v.is_null())
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The vendor conversation a stored record names. A session's context can be
/// edited through the API and the id is an argument of the vendor CLI, so only
/// letters, digits, `-` and `_` make one (the vendors' are UUIDs or `ses_…`),
/// and none that reads as an option.
#[must_use]
pub fn vendor_id(record: &Value) -> Option<&str> {
    record.get("id").and_then(Value::as_str).filter(|id| {
        !id.is_empty()
            && !id.starts_with('-')
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

/// `loadCliSession` over a session's context: the stored record when its
/// fingerprint and generation match and it is not older than a /clear.
#[must_use]
pub fn usable_record(context: &Value, key: &str, fingerprint: &str) -> Option<Value> {
    let rec = context.get("cliSessions")?.get(key)?;
    if rec.get("fingerprint").and_then(Value::as_str) != Some(fingerprint) {
        return None;
    }
    vendor_id(rec)?;
    let generation = session_generation(context);
    if rec.get("generation").and_then(Value::as_str) != Some(generation.as_str()) {
        return None;
    }
    if let Some(cleared) = context
        .get("clearedAt")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
    {
        let used = rec
            .get("lastUsedAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if used <= cleared {
            return None;
        }
    }
    Some(rec.clone())
}

#[derive(Default)]
struct Claims {
    holders: HashMap<String, String>,
    by_agent: HashMap<String, HashSet<String>>,
}

static CLAIMS: LazyLock<Mutex<Claims>> = LazyLock::new(Mutex::default);

fn slot(session_id: &str, key: &str) -> String {
    format!("{session_id}\0{key}")
}

/// `claimCliSession`: false when another live agent already holds `key`.
pub fn claim_cli_session(session_id: &str, key: &str, agent_id: &str) -> bool {
    let mut c = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
    let slot = slot(session_id, key);
    if c.holders.get(&slot).is_some_and(|h| h != agent_id) {
        return false;
    }
    c.holders.insert(slot.clone(), agent_id.to_owned());
    c.by_agent
        .entry(agent_id.to_owned())
        .or_default()
        .insert(slot);
    true
}

/// `cliSessionHolder`.
#[must_use]
pub fn cli_session_holder(session_id: &str, key: &str) -> Option<String> {
    let c = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
    c.holders.get(&slot(session_id, key)).cloned()
}

/// `releaseCliSessions`.
pub fn release_cli_sessions(agent_id: &str) {
    let mut c = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
    for slot in c.by_agent.remove(agent_id).unwrap_or_default() {
        if c.holders.get(&slot).is_some_and(|h| h == agent_id) {
            c.holders.remove(&slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_fingerprint_and_claims() {
        assert_eq!(
            root_cli_session_key("Claude Code", Some("u")),
            "Claude Code@@u"
        );
        assert_eq!(
            child_cli_session_key("Codex CLI", &owned_resume_key("k", None)),
            "Codex CLI::k"
        );
        // Node: createHash('sha256').update('["m","/w","p","i"]').digest('hex').slice(0, 16)
        for (model, cwd, identity, instructions, node) in [
            ("m", "/w", "p", "i", "d2f6f7656ab8dbef"),
            ("", "", "", "", "695e6e3a76cac61b"),
            (
                "claude-sonnet",
                "/repo/é 😀",
                r#"[{"name":"x"}]"#,
                "line 1\nline 2",
                "ac95ffd72f160ae8",
            ),
            ("a|b", "c", "d", "e", "4e861599aeb3929e"),
            ("a", "b|c", "d", "e", "3193493f7512238f"),
        ] {
            assert_eq!(fingerprint_run(model, cwd, identity, instructions), node);
        }
        let ctx = json!({ "clearedAt": "2026-01-02", "cliSessions": { "k": {
            "id": "v", "fingerprint": "f", "generation": "2026-01-02", "lastUsedAt": "2026-01-01" } } });
        assert!(
            usable_record(&ctx, "k", "f").is_none(),
            "older than the clear"
        );
        let named = |id: Value| {
            json!({ "cliSessions": { "k": {
                "id": id, "fingerprint": "f", "generation": "", "lastUsedAt": "2026-01-01" } } })
        };
        for id in ["v-1", "ses_1Ab", "019b2c1e-7f7e-7000-8000-000000000000"] {
            assert!(usable_record(&named(json!(id)), "k", "f").is_some());
        }
        for id in [
            json!("--settings=x"),
            json!("-c"),
            json!("a b"),
            json!("../a"),
            json!("a=b"),
            json!("é"),
            json!(""),
            json!(1),
            Value::Null,
        ] {
            assert!(
                usable_record(&named(id.clone()), "k", "f").is_none(),
                "{id}"
            );
        }
        assert!(claim_cli_session("s", "k", "a"));
        assert!(!claim_cli_session("s", "k", "b"));
        release_cli_sessions("a");
        assert!(claim_cli_session("s", "k", "b"));
        release_cli_sessions("b");
    }
}
