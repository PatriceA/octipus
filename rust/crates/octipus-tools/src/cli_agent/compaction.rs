//! Native CLI compaction (src/core/cli-compaction.ts): the vendor CLI compacts
//! its own conversation in place, so the session's vendor id stays valid.
//! Claude Code answers `/compact` on stdin, Codex over its app-server
//! protocol, Muse Code over its session protocol (`muse serve`).

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::complete::exec;
use super::vendors::msp_line;

type Env = Vec<(String, String)>;

const TIMEOUT: Duration = Duration::from_mins(5);
const MAX_RESPONSE: usize = 16 * 1024 * 1024;

/// What the compaction pass cost (`CompletionResult['usage']`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub available: bool,
}

fn n(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

/// Claude Code's `--print --resume <id>` stream: its usage, and whether it
/// confirmed the compaction.
pub fn parse_claude(output: &str, session_id: &str) -> (CompactUsage, Result<(), String>) {
    let events: Vec<Value> = output
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let mut usage = CompactUsage::default();
    if let Some(r) = events
        .iter()
        .rfind(|e| e["type"] == "result")
        .and_then(|e| e.get("usage"))
        .filter(|u| u.is_object())
    {
        let input = n(r, "input_tokens")
            + n(r, "cache_read_input_tokens")
            + n(r, "cache_creation_input_tokens");
        usage = CompactUsage {
            input_tokens: input,
            output_tokens: n(r, "output_tokens"),
            cache_read_tokens: r.get("cache_read_input_tokens").and_then(Value::as_u64),
            cache_creation_tokens: r.get("cache_creation_input_tokens").and_then(Value::as_u64),
            available: true,
        };
    }
    let confirmed = events.iter().any(|e| {
        e["type"] == "system" && e["subtype"] == "compact_boundary" && e["session_id"] == session_id
    });
    let failed = events
        .iter()
        .any(|e| e["type"] == "result" && e["is_error"] == true);
    let done = if confirmed && !failed {
        Ok(())
    } else {
        Err("CLI did not confirm native compaction. The existing session was retained.".into())
    };
    (usage, done)
}

/// Claude Code: `/compact [focus]` on stdin, resumed on the session's model
/// with no tool, no MCP server and no hook.
///
/// `personal`: a personal row reads no settings file from its owner's home.
pub async fn compact_claude(
    binary: &Path,
    env: &Env,
    cwd: &Path,
    session_id: &str,
    model: Option<&str>,
    personal: bool,
    instructions: &str,
) -> (CompactUsage, Result<(), String>) {
    let mut args: Vec<String> = vec!["--print".into(), "--resume".into(), session_id.into()];
    if let Some(m) = model {
        args.extend(["--model".into(), m.into()]);
    }
    args.extend(
        [
            "--output-format",
            "stream-json",
            "--verbose",
            "--tools",
            "",
            "--strict-mcp-config",
        ]
        .map(String::from),
    );
    if personal {
        args.push("--setting-sources=".into());
    }
    args.extend(["--settings".into(), r#"{"disableAllHooks":true}"#.into()]);
    let stdin = if instructions.is_empty() {
        "/compact".to_owned()
    } else {
        format!("/compact {instructions}")
    };
    match exec(binary, &args, env, cwd, &stdin, TIMEOUT).await {
        Ok(out) => parse_claude(&out, session_id),
        Err(e) => (CompactUsage::default(), Err(e)),
    }
}

/// One request/response vendor session on stdio: `start` is written first;
/// `on` reads each message and pushes the lines to answer, and returns
/// `Some(outcome)` once the pass is decided. After a success the CLI gets
/// `linger` to exit on its own (its session log is flushed at end of input),
/// then it is killed.
#[allow(clippy::too_many_arguments)] // one spawn: label, command line, environment, start, linger, handler
async fn drive(
    label: &str,
    binary: &Path,
    args: &[String],
    env: &Env,
    cwd: &Path,
    start: String,
    linger: Duration,
    mut on: impl FnMut(&Value, &mut Vec<String>) -> Option<Result<(), String>>,
) -> Result<(), String> {
    let mut child = tokio::process::Command::new(binary)
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Never echo provider output or credentials.
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| format!("Could not start {label} compaction."))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(format!("Could not start {label} compaction."));
    };
    let closed = || format!("{label} compaction connection closed.");
    stdin
        .write_all(start.as_bytes())
        .await
        .map_err(|_| closed())?;
    let mut lines = BufReader::new(stdout).lines();
    let mut read = 0usize;
    let pass = async {
        loop {
            let Some(line) = lines.next_line().await.map_err(|_| closed())? else {
                let how = match child.wait().await.ok().and_then(|s| s.code()) {
                    Some(c) => format!("exit {c}"),
                    None => "signal".into(),
                };
                return Err(format!(
                    "{label} exited before confirming compaction ({how}); session retained."
                ));
            };
            read += line.len();
            if read > MAX_RESPONSE {
                return Err(format!(
                    "{label} compaction response exceeded its size limit."
                ));
            }
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let mut reply = Vec::new();
            let outcome = on(&message, &mut reply);
            for r in reply {
                stdin.write_all(r.as_bytes()).await.map_err(|_| closed())?;
            }
            if let Some(o) = outcome {
                return o;
            }
        }
    };
    let out = tokio::time::timeout(TIMEOUT, pass)
        .await
        .unwrap_or_else(|_| Err(format!("{label} compaction timed out; session retained.")));
    if out.is_ok() && !linger.is_zero() {
        drop(stdin);
        let _ = tokio::time::timeout(linger, child.wait()).await;
    }
    // Reaped before returning (timeout, error, or linger over): the caller
    // disposes the vendor's home next, which must not race a live child.
    let _ = child.kill().await;
    out
}

fn line(v: &Value) -> String {
    format!("{v}\n")
}

/// Codex: `app-server`, `thread/resume`, `thread/compact/start`, then the
/// compaction turn's outcome. `servers`: the MCP servers to switch off.
pub async fn compact_codex(
    binary: &Path,
    env: &Env,
    cwd: &Path,
    thread_id: &str,
    servers: &[String],
) -> (CompactUsage, Result<(), String>) {
    // Codex splits dotted override paths literally: quoted names go inside a TOML table.
    let off: Vec<String> = servers
        .iter()
        .map(|s| format!("{}={{enabled=false}}", Value::from(s.as_str())))
        .collect();
    let args = vec![
        "app-server".to_owned(),
        "-c".to_owned(),
        format!("mcp_servers={{{}}}", off.join(",")),
    ];
    let start = line(&json!({"id": 1, "method": "initialize",
        "params": {"clientInfo": {"name": "octipus_compact", "version": "1.0.0"}}}));
    let (mut requested, mut turn, mut item_done) = (false, None::<String>, false);
    let mut usage = CompactUsage::default();
    let result = drive(
        "Codex",
        binary,
        &args,
        env,
        cwd,
        start,
        Duration::ZERO,
        |m, out| {
            if m.get("error").is_some_and(|e| !e.is_null()) {
                return Some(Err("Codex rejected native compaction; session retained.".into()));
            }
            let id = m.get("id").filter(|i| !i.is_null());
            match id.and_then(Value::as_u64) {
                Some(1) => {
                    out.push(line(&json!({"method": "initialized", "params": {}})));
                    out.push(line(&json!({"id": 2, "method": "thread/resume",
                        "params": {"threadId": thread_id, "cwd": cwd, "approvalPolicy": "never", "sandbox": "read-only"}})));
                }
                Some(2) => {
                    if m["result"]["thread"]["id"] != thread_id {
                        return Some(Err("Codex resumed an unexpected thread.".into()));
                    }
                    requested = true;
                    out.push(line(&json!({"id": 3, "method": "thread/compact/start",
                        "params": {"threadId": thread_id}})));
                }
                _ if requested && m["params"]["threadId"] == thread_id => {
                    let p = &m["params"];
                    match m["method"].as_str() {
                        Some("thread/tokenUsage/updated") if p["tokenUsage"]["last"].is_object() => {
                            let l = &p["tokenUsage"]["last"];
                            usage = CompactUsage {
                                input_tokens: n(l, "inputTokens"),
                                output_tokens: n(l, "outputTokens"),
                                cache_read_tokens: l.get("cachedInputTokens").and_then(Value::as_u64),
                                cache_creation_tokens: None,
                                available: true,
                            };
                        }
                        Some("turn/started") => {
                            turn = p["turn"]["id"].as_str().map(str::to_owned);
                        }
                        Some("item/completed")
                            if turn.is_some()
                                && p["turnId"].as_str() == turn.as_deref()
                                && p["item"]["type"] == "contextCompaction" =>
                        {
                            item_done = true;
                        }
                        Some("turn/completed")
                            if turn.is_some() && p["turn"]["id"].as_str() == turn.as_deref() =>
                        {
                            return Some(if p["turn"]["status"] == "completed" && item_done {
                                Ok(())
                            } else {
                                Err("Codex compaction failed; session retained.".into())
                            });
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            if let (Some(_), Some(id)) = (m.get("method"), id) {
                out.push(line(&json!({"id": id, "error": {"code": -32601,
                    "message": "Maintenance does not accept tool or approval requests"}})));
            }
            None
        },
    )
    .await;
    (usage, result)
}

/// Muse Code: `muse serve`, `session/resume`, `session/compact`. `Ok(Some(reason))`:
/// muse found nothing to compact.
///
/// # Errors
/// The CLI refused, closed, or did not confirm within five minutes.
pub async fn compact_muse(
    binary: &Path,
    env: &Env,
    cwd: &Path,
    session_id: &str,
) -> Result<Option<String>, String> {
    let args = [
        "serve",
        "--disable-request-user-input",
        "-c",
        "run.reminder_roster=[]",
    ]
    .map(String::from);
    let command = || uuid::Uuid::now_v7().to_string();
    let start = msp_line(
        Some(1),
        "initialize",
        Some(json!({"clientInfo": {"name": "octipus_compact", "version": "1.0.0"}})),
    ) + &msp_line(None, "initialized", None)
        + &msp_line(
            Some(2),
            "session/resume",
            Some(json!({"commandId": command(), "sessionId": session_id, "excludeItems": true})),
        );
    let mut noop = None;
    drive(
        "Muse Code",
        binary,
        &args,
        env,
        cwd,
        start,
        Duration::from_secs(10),
        |m, out| {
            if let Some(e) = m.get("error").filter(|e| !e.is_null()) {
                let reason = e["data"]["reason"]
                    .as_str()
                    .or_else(|| e["message"].as_str())
                    .unwrap_or_default();
                return Some(Err(if reason == "compaction_unavailable" {
                    "Muse Code cannot compact this session: it knows no context limit for its model. `muse serve` reads that from the model catalog `muse exec` or the interactive `muse` cache, and fetches none itself; run either once as this account. Session retained.".into()
                } else {
                    format!("Muse Code refused compaction ({reason}); session retained.")
                }));
            }
            if let (Some(method), Some(_)) = (m["method"].as_str(), m.get("id").filter(|i| !i.is_null())) {
                return Some(Err(format!(
                    "Muse Code asked for {method} during compaction; session retained."
                )));
            }
            if m["id"] == 2 {
                out.push(msp_line(
                    Some(3),
                    "session/compact",
                    Some(json!({"commandId": command(), "sessionId": session_id})),
                ));
            } else if m["id"] == 3 && m["result"]["status"] == "noop" {
                noop = Some(m["result"]["reason"].as_str().unwrap_or("noop").to_owned());
                return Some(Ok(()));
            } else if m["method"] == "item/completed"
                && m["params"]["item"]["kind"] == "compaction"
                && m["params"]["sessionId"] == session_id
            {
                let item = &m["params"]["item"];
                let reason = item["reason"].as_str();
                return Some(match item["outcome"].as_str() {
                    Some("compacted") => Ok(()),
                    Some("noop") => {
                        noop = Some(reason.unwrap_or("noop").to_owned());
                        Ok(())
                    }
                    other => Err(format!(
                        "Muse Code compaction {}{}; session retained.",
                        other.unwrap_or("null"),
                        reason.map_or_else(String::new, |r| format!(" ({r})"))
                    )),
                });
            }
            None
        },
    )
    .await?;
    Ok(noop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_needs_the_compact_boundary_of_its_own_session() {
        let ok = r#"{"type":"system","subtype":"compact_boundary","session_id":"s1"}
{"type":"result","usage":{"input_tokens":3,"cache_read_input_tokens":2,"output_tokens":4}}"#;
        let (u, r) = parse_claude(ok, "s1");
        assert_eq!((u.input_tokens, u.output_tokens, r.is_ok()), (5, 4, true));
        assert!(parse_claude(ok, "other").1.is_err());
        let failed = format!("{ok}\n{}", r#"{"type":"result","is_error":true}"#);
        assert!(parse_claude(&failed, "s1").1.is_err());
    }
}
