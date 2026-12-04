//! Codex live context telemetry (src/core/cli-runtime-info.ts
//! `codexContextFromLog`/`codexContextReader`): the current model, effort and
//! last-request usage, read from the tail of the exact thread's rollout log
//! under the run's credential home. Never a CLI prompt.

use std::fs::File;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// How much of the log's end is read.
const TAIL_BYTES: u64 = 256 * 1024;
/// Lookups after which a missing log is no longer searched for.
const MAX_MISSES: u32 = 3;

/// JS truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `input + output` as JS adds them: integers stay integers.
fn add(input: &Value, output: Option<&Value>) -> Value {
    let output = output.filter(|o| o.as_f64().is_some_and(|n| n > 0.0));
    match (input.as_u64(), output.map(Value::as_u64)) {
        (Some(i), None) => json!(i),
        (Some(i), Some(Some(o))) => json!(i.saturating_add(o)),
        _ => json!(
            input.as_f64().unwrap_or_default() + output.and_then(Value::as_f64).unwrap_or_default()
        ),
    }
}

/// `codexContextFromLog(tail)`: `None` when nothing in the tail was recognised.
#[must_use]
pub fn codex_context_from_log(tail: &str) -> Option<Map<String, Value>> {
    let mut result = Map::new();
    result.insert("source".into(), json!("CLI session log"));
    let mut recognized = false;
    for line in tail.split('\n') {
        // A bounded tail may begin/end inside a record.
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(p) = row.get("payload").filter(|p| truthy(p)) else {
            continue;
        };
        let kind = row.get("type").and_then(Value::as_str);
        if kind == Some("turn_context") {
            if let Some(m) = p.get("model").filter(|m| m.is_string()) {
                result.insert("model".into(), m.clone());
                recognized = true;
            }
            if let Some(e) = p.get("effort").filter(|e| e.is_string()) {
                result.insert("effort".into(), e.clone());
            }
        }
        if kind == Some("event_msg") && p.get("type").and_then(Value::as_str) == Some("token_count")
        {
            let info = p.get("info");
            let usage = info.and_then(|i| i.get("last_token_usage"));
            if let Some(input) = usage
                .and_then(|u| u.get("input_tokens"))
                .filter(|i| i.as_f64().is_some_and(|n| n >= 0.0))
            {
                let output = usage.and_then(|u| u.get("output_tokens"));
                result.insert("usedTokens".into(), add(input, output));
                recognized = true;
                match row.get("timestamp") {
                    Some(at) => result.insert("at".into(), at.clone()),
                    None => result.remove("at"),
                };
            }
            if let Some(w) = info
                .and_then(|i| i.get("model_context_window"))
                .filter(|w| w.as_f64().is_some_and(|n| n > 0.0))
            {
                result.insert("contextWindow".into(), w.clone());
            }
        }
    }
    recognized.then_some(result)
}

/// `codexContextReader(id, env)`: finds the thread's log once, then reads its tail.
#[derive(Debug)]
pub struct CodexContextReader {
    id: String,
    home: PathBuf,
    path: Option<PathBuf>,
    misses: u32,
}

impl CodexContextReader {
    /// The reader for thread `id` under the run's `CODEX_HOME` (or `$HOME/.codex`).
    #[must_use]
    pub fn new(id: &str, env: &[(String, String)]) -> Self {
        let var = |k: &str| {
            env.iter()
                .find(|(key, v)| key == k && !v.is_empty())
                .map(|(_, v)| PathBuf::from(v))
        };
        let home = var("CODEX_HOME").unwrap_or_else(|| {
            var("HOME")
                .or_else(|| var("USERPROFILE"))
                .or_else(std::env::home_dir)
                .unwrap_or_default()
                .join(".codex")
        });
        Self {
            id: id.to_owned(),
            home,
            path: None,
            misses: 0,
        }
    }

    fn valid_id(&self) -> bool {
        self.id.len() == 36 && self.id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    }

    /// `sessions/*/*/*/*<id>.jsonl` under the home, first match in name order.
    fn find(&self) -> Option<PathBuf> {
        let suffix = format!("{}.jsonl", self.id);
        let mut level = vec![self.home.join("sessions")];
        for _ in 0..3 {
            level = level
                .iter()
                .flat_map(|d| sorted_entries(d))
                .filter(|p| p.is_dir())
                .collect();
        }
        level.iter().flat_map(|d| sorted_entries(d)).find(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(&suffix))
        })
    }

    /// One reading (`null` when the log is missing or unreadable).
    // ponytail: synchronous, bounded read (256 KiB) on the run's event loop;
    // move to spawn_blocking if logs ever live on slow storage.
    pub fn read(&mut self) -> Option<Map<String, Value>> {
        if !self.valid_id() || self.misses > MAX_MISSES {
            return None;
        }
        if self.path.is_none() {
            self.path = self.find();
            if self.path.is_none() {
                self.misses += 1;
                return None;
            }
        }
        let path = self.path.as_deref()?;
        match tail(path) {
            Ok(text) => codex_context_from_log(&text),
            Err(e) => {
                if e.kind() != ErrorKind::NotFound {
                    tracing::warn!(code = ?e.kind(), "CLI session context cannot be read");
                }
                None
            }
        }
    }
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(Result::ok).map(|e| e.path()).collect(),
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                tracing::warn!(code = ?e.kind(), "CLI session log location unavailable");
            }
            Vec::new()
        }
    };
    out.sort();
    out
}

fn tail(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let len = size.min(TAIL_BYTES);
    file.seek(SeekFrom::Start(size - len))?;
    let mut bytes = Vec::new();
    file.take(len).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn reads_the_last_context_from_a_partial_tail() {
        let log = [
            r#"tial":1}"#,
            r#"{"type":"turn_context","payload":{"model":"gpt-5","effort":"high"}}"#,
            r#"{"type":"event_msg","timestamp":"T1","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":40,"output_tokens":7},"model_context_window":200000}}}"#,
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50,"output_tokens":0}}}}"#,
        ]
        .join("\n");
        let got = codex_context_from_log(&log).unwrap();
        assert_eq!(
            Value::Object(got),
            json!({ "source": "CLI session log", "model": "gpt-5", "effort": "high", "usedTokens": 50, "contextWindow": 200_000 })
        );
        assert!(codex_context_from_log(r#"{"type":"turn_context","payload":{}}"#).is_none());
    }

    #[test]
    fn reader_finds_the_thread_log_and_gives_up_after_misses() {
        let home = tempfile::tempdir().unwrap();
        let id = "0b5c2a1e-1111-4222-8333-444455556666";
        let env = vec![("CODEX_HOME".to_owned(), home.path().display().to_string())];
        let mut reader = CodexContextReader::new(id, &env);
        for _ in 0..=MAX_MISSES {
            assert!(reader.read().is_none());
        }
        let dir = home.path().join("sessions/2026/12/04");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("rollout-x-{id}.jsonl")),
            r#"{"type":"turn_context","payload":{"model":"m"}}"#,
        )
        .unwrap();
        assert!(reader.read().is_none(), "gave up after {MAX_MISSES} misses");
        let mut fresh = CodexContextReader::new(id, &env);
        assert_eq!(fresh.read().unwrap()["model"], "m");
        assert!(CodexContextReader::new("bad", &env).read().is_none());
    }
}
