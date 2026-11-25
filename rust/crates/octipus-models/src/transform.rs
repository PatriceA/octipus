//! History repair before a request is built, ported from
//! `src/models/message-transform.ts` and `providers/gemini-history.ts`.

use std::sync::LazyLock;

use regex::Regex;

use crate::prompt_cache::sha256_hex;
use crate::{Message, Role, js};

/// `tc-` and the first 60 hex digits of the id's SHA-256.
fn hashed(id: &str) -> String {
    format!("tc-{}", &sha256_hex(id)[..60])
}

/// Node's `normalizeToolCallId`: at most 64 characters of `[A-Za-z0-9_-]`.
/// Ids that are too long, or that are nothing but invalid characters, become
/// a stable hash. Idempotent.
#[must_use]
pub fn normalize_tool_call_id(id: &str) -> String {
    if id.is_empty() {
        return String::new();
    }
    let cleaned: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if cleaned.is_empty() || cleaned.len() > 64 {
        hashed(id)
    } else {
        cleaned
    }
}

const MISSING_RESULT: &str = "[no result recorded — tool response missing from history]";

/// Node's `sanitizeToolMessages`: tool messages that answer no call are
/// dropped, and a call without a following answer gets a placeholder one.
#[must_use]
pub fn sanitize_tool_messages(messages: Vec<Message>) -> Vec<Message> {
    let valid: Vec<String> = messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| m.tool_calls.iter().map(|c| c.id.clone()))
        .collect();
    let filtered: Vec<Message> = messages
        .into_iter()
        .filter(|m| {
            m.role != Role::Tool || m.tool_call_id.as_ref().is_some_and(|id| valid.contains(id))
        })
        .collect();
    let mut out = Vec::with_capacity(filtered.len());
    let mut i = 0;
    while i < filtered.len() {
        let msg = &filtered[i];
        out.push(msg.clone());
        i += 1;
        if msg.role != Role::Assistant || msg.tool_calls.is_empty() {
            continue;
        }
        // A Map in Node: a repeated id keeps its first position and its last name.
        let mut expected: Vec<(&str, &str)> = Vec::new();
        for c in &msg.tool_calls {
            match expected.iter_mut().find(|(id, _)| *id == c.id) {
                Some(entry) => entry.1 = &c.name,
                None => expected.push((&c.id, &c.name)),
            }
        }
        let mut seen = Vec::new();
        while i < filtered.len() && filtered[i].role == Role::Tool {
            if let Some(id) = &filtered[i].tool_call_id {
                seen.push(id.as_str());
            }
            out.push(filtered[i].clone());
            i += 1;
        }
        for (id, name) in expected {
            if !seen.contains(&id) {
                let mut placeholder = Message::new(Role::Tool, MISSING_RESULT);
                placeholder.tool_call_id = Some(id.to_owned());
                placeholder.name = Some(name.to_owned());
                out.push(placeholder);
            }
        }
    }
    out
}

static THINKING_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<(?:think|thinking|reasoning)>[\s\S]*?</(?:think|thinking|reasoning)>")
        .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
});

/// Node's `transformMessagesForProvider`: tool-call ids normalised,
/// `<think>`-style blocks stripped from assistant text, pairing enforced.
#[must_use]
pub fn transform_messages_for_provider(messages: &[Message]) -> Vec<Message> {
    let mapped = messages
        .iter()
        .map(|m| {
            let mut m = m.clone();
            for c in &mut m.tool_calls {
                c.id = normalize_tool_call_id(&c.id);
            }
            if m.role == Role::Tool
                && let Some(id) = m.tool_call_id.as_mut().filter(|id| !id.is_empty())
            {
                *id = normalize_tool_call_id(id);
            }
            if m.role == Role::Assistant {
                m.content = js::trim(&THINKING_BLOCK.replace_all(&m.content, "")).to_owned();
            }
            m
        })
        .collect();
    sanitize_tool_messages(mapped)
}

/// Node's `sanitizeGeminiHistory`: every tool call answered right after its
/// call (ids synthesised where missing), a call turn preceded by a user or
/// tool turn, stray tool turns and empty turns dropped.
pub(crate) fn sanitize_gemini_history(messages: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let msg = &messages[i];
        i += 1;
        if msg.role == Role::Assistant && !msg.tool_calls.is_empty() {
            let mut synthesized = false;
            let mut call_msg = msg.clone();
            for (idx, c) in call_msg.tool_calls.iter_mut().enumerate() {
                if js::trim(&c.id).is_empty() {
                    synthesized = true;
                    c.id = format!("call_{idx}");
                }
            }
            let mut responses = Vec::new();
            while i < messages.len() && messages[i].role == Role::Tool {
                responses.push(&messages[i]);
                i += 1;
            }
            // A Map in Node: the last response for a key wins.
            let key = |idx: usize, r: &Message| match &r.tool_call_id {
                Some(id) if !js::trim(id).is_empty() => id.clone(),
                _ => format!("call_{idx}"),
            };
            if !out
                .last()
                .is_some_and(|p| matches!(p.role, Role::User | Role::Tool))
            {
                out.push(Message::user("(continuing)"));
            }
            if synthesized {
                call_msg.provider_raw = None;
            }
            let calls = call_msg.tool_calls.clone();
            out.push(call_msg);
            for c in calls {
                let resp = responses
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(idx, r)| key(*idx, r) == c.id);
                let mut answer = resp.map_or_else(
                    || {
                        let mut m = Message::new(Role::Tool, "No result provided");
                        m.name = Some(c.name.clone());
                        m
                    },
                    |(_, r)| (*r).clone(),
                );
                answer.tool_call_id = Some(c.id.clone());
                out.push(answer);
            }
            continue;
        }
        if msg.role == Role::Tool || js::trim(&msg.content).is_empty() {
            continue;
        }
        out.push(msg.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolCall;
    use serde_json::json;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "t".into(),
            arguments: json!({}),
        }
    }

    #[test]
    fn ids_are_normalised_and_hashed() {
        assert_eq!(normalize_tool_call_id("call|abc:1"), "callabc1");
        assert_eq!(normalize_tool_call_id("|||"), hashed("|||"));
        let long = "x".repeat(65);
        assert_eq!(normalize_tool_call_id(&long).len(), 63);
        let once = normalize_tool_call_id(&long);
        assert_eq!(normalize_tool_call_id(&once), once);
    }

    #[test]
    fn pairing_is_enforced_both_ways() {
        let orphan = Message::tool_result(&call("nope"), "x");
        let out = sanitize_tool_messages(vec![
            Message::user("q"),
            Message::assistant("", vec![call("a"), call("b")]),
            Message::tool_result(&call("a"), "ra"),
            orphan,
        ]);
        let roles: Vec<_> = out
            .iter()
            .map(|m| (m.role, m.tool_call_id.clone()))
            .collect();
        assert_eq!(
            roles,
            vec![
                (Role::User, None),
                (Role::Assistant, None),
                (Role::Tool, Some("a".into())),
                (Role::Tool, Some("b".into())),
            ]
        );
        assert_eq!(out[3].content, MISSING_RESULT);
    }

    #[test]
    fn thinking_is_stripped_from_assistant_text() {
        let out = transform_messages_for_provider(&[Message::assistant(
            " <think>x</think>answer<reasoning>y</reasoning> ",
            vec![],
        )]);
        assert_eq!(out[0].content, "answer");
    }
}
