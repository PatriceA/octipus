//! The MCP stdio exchange both runtimes speak: one session is `initialize`,
//! `notifications/initialized` and the requests as JSON lines, then EOF;
//! the server's answers come back as JSON lines.

use serde_json::{Value, json};

use crate::PluginError;

/// What one exchange gave back.
#[derive(Debug, Clone, Default)]
pub struct Session {
    /// The JSON-RPC answers, in the order the server wrote them.
    pub answers: Vec<Value>,
    /// What the server wrote to stderr (capped), for diagnostics.
    pub stderr: String,
}

/// The session's lines for `requests` (ids from 2) and those ids.
pub(crate) fn lines(requests: Vec<(&str, Value)>) -> (Vec<Value>, Vec<u64>) {
    let mut lines = vec![
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": { "name": "octipus", "version": env!("CARGO_PKG_VERSION") },
        }}),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    ];
    let ids: Vec<u64> = (2..).take(requests.len()).collect();
    for ((method, params), id) in requests.into_iter().zip(&ids) {
        lines.push(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    }
    (lines, ids)
}

/// JSON lines from a server's stdout; blank lines skipped.
pub(crate) fn parse_answers(raw: &[u8]) -> Result<Vec<Value>, PluginError> {
    raw.split(|b| *b == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .map(|line| {
            serde_json::from_slice(line).map_err(|e| {
                PluginError::Protocol(format!("the server wrote a line that is not JSON: {e}"))
            })
        })
        .collect()
}

/// The `result` of each request `ids`, or the server's refusal.
pub(crate) fn results(session: &Session, ids: &[u64]) -> Result<Vec<Value>, PluginError> {
    ids.iter()
        .map(|id| {
            let answer = session
                .answers
                .iter()
                .find(|a| a.get("id").and_then(Value::as_u64) == Some(*id))
                .ok_or_else(|| {
                    PluginError::Protocol(format!(
                        "the server did not answer request {id}{}",
                        stderr_suffix(&session.stderr)
                    ))
                })?;
            if let Some(err) = answer.get("error") {
                return Err(PluginError::Protocol(format!("the server refused: {err}")));
            }
            Ok(answer.get("result").cloned().unwrap_or(Value::Null))
        })
        .collect()
}

pub(crate) fn list_request() -> (&'static str, Value) {
    ("tools/list", json!({}))
}

pub(crate) fn call_request(
    tool: &str,
    arguments: &Value,
    meta: Option<&Value>,
) -> (&'static str, Value) {
    let mut params = json!({ "name": tool, "arguments": arguments });
    if let Some(meta) = meta {
        params["_meta"] = meta.clone();
    }
    ("tools/call", params)
}

pub(crate) fn tools_of(mut results: Vec<Value>) -> Result<Vec<Value>, PluginError> {
    results
        .pop()
        .and_then(|r| r.get("tools").and_then(Value::as_array).cloned())
        .ok_or_else(|| PluginError::Protocol("tools/list answered without tools".into()))
}

pub(crate) fn stderr_suffix(stderr: &str) -> String {
    let s = stderr.trim();
    if s.is_empty() {
        String::new()
    } else {
        format!(": {}", s.chars().take(2000).collect::<String>())
    }
}
