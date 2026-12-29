//! The plugin testing kit (the Rust side of `plugin-sdk/testing.ts`):
//!
//! - [`FakeHost`]: an Octipus host API on a local port that records every
//!   request and answers as a test says, for end-to-end tests of a wasm
//!   plugin (its `wasi:http` calls really go there);
//! - [`check_plugin`]: the contract check `octipus plugin test` runs: the
//!   manifest, the component, `initialize`, `tools/list` against the
//!   declared tools, and a dry run of every tool on fixture arguments.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::IntoResponse;
use serde_json::{Value, json};

use octipus_tools::egress_proxy::{
    HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER, egress_stamp_valid,
};

use crate::PluginError;
use crate::wasm::{Grants, Limits, WasmPlugin, WasmRuntime};

/// One request the plugin made to the host API.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    /// `GET`, `POST`, ...
    pub method: String,
    /// The path, e.g. `/api/plugin-host/web/read`.
    pub path: String,
    /// The `authorization` header.
    pub auth: Option<String>,
    /// The JSON body (`null` when none or not JSON).
    pub body: Value,
    /// The `x-octipus-plugin-egress` stamp, and whether its secret was a
    /// live one when the request arrived (`egressStampValid`).
    pub egress: Option<(String, bool)>,
}

/// How the fake host answers: status and JSON body.
pub type Answer = Arc<dyn Fn(&Seen) -> (u16, Value) + Send + Sync>;

#[derive(Clone)]
struct Shared {
    seen: Arc<Mutex<Vec<Seen>>>,
    answer: Arc<Mutex<Answer>>,
}

/// A fake Octipus host API on `127.0.0.1`, stopped when dropped.
pub struct FakeHost {
    /// Its origin, `http://127.0.0.1:<port>`.
    pub url: String,
    shared: Shared,
    task: tokio::task::JoinHandle<()>,
}

async fn record(
    State(s): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let seen = Seen {
        method: method.to_string(),
        path: uri.path().to_owned(),
        auth: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        egress: headers
            .get(HOST_API_EGRESS_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|label| {
                let key = headers
                    .get(HOST_API_EGRESS_KEY_HEADER)
                    .and_then(|v| v.to_str().ok());
                (label.to_owned(), egress_stamp_valid(label, key))
            }),
    };
    let answer = s
        .answer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let (status, out) = answer(&seen);
    s.seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(seen);
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        axum::Json(out),
    )
}

impl FakeHost {
    /// Start one; every request gets `answer`'s reply.
    ///
    /// # Errors
    /// When no local port can be bound.
    pub async fn start(answer: Answer) -> std::io::Result<Self> {
        let shared = Shared {
            seen: Arc::default(),
            answer: Arc::new(Mutex::new(answer)),
        };
        let app = Router::new().fallback(record).with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move {
            // The server ends when the task is aborted (drop).
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { url, shared, task })
    }

    /// The requests so far.
    pub fn seen(&self) -> Vec<Seen> {
        self.shared
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Forget the requests so far.
    pub fn clear(&self) {
        self.shared
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Answer from now on with `answer`.
    pub fn answer_with(&self, answer: Answer) {
        *self
            .shared
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = answer;
    }

    /// Grants that let a plugin reach this host API (and nothing else).
    #[must_use]
    pub fn grants(&self) -> Grants {
        Grants {
            host_api: Some(self.url.clone()),
            ..Grants::default()
        }
    }

    /// The `_meta` of a tool call carrying a host grant with `scopes`.
    #[must_use]
    pub fn meta(&self, scopes: &[&str]) -> Value {
        json!({ "octipus/host": { "url": self.url, "token": "ocph_test", "scopes": scopes } })
    }
}

impl Drop for FakeHost {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What [`check_plugin`] found.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Problems that make the plugin unusable.
    pub errors: Vec<String>,
    /// Notes: a tool that refused fixture input, for instance.
    pub warnings: Vec<String>,
    /// The checks that passed, as `✓` lines.
    pub passed: Vec<String>,
}

impl Report {
    /// No errors.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Arguments that satisfy a tool's `inputSchema` in shape: each required
/// property gets the first `enum` value, `"test"`, `1`, `false`, an array of
/// one fixture item or `{}`.
pub fn fixture_args(schema: &Value) -> Value {
    fn value(s: &Value) -> Value {
        if let Some(first) = s
            .get("enum")
            .and_then(Value::as_array)
            .and_then(|e| e.first())
        {
            return first.clone();
        }
        match s.get("type").and_then(Value::as_str) {
            Some("number" | "integer") => json!(1),
            Some("boolean") => json!(false),
            Some("array") => json!([value(s.get("items").unwrap_or(&Value::Null))]),
            Some("object") => fixture_args(s),
            _ => json!("test"),
        }
    }
    let mut out = serde_json::Map::new();
    let props = schema.get("properties");
    for key in schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        out.insert(
            key.to_owned(),
            value(props.and_then(|p| p.get(key)).unwrap_or(&Value::Null)),
        );
    }
    Value::Object(out)
}

/// The contract check of a built `wasm` plugin: `dir` holds the manifest,
/// `wasm` is the component (the built `entry`). Tool dry runs go to a
/// [`FakeHost`] that answers `{}` to everything, with all declared scopes.
#[allow(clippy::too_many_lines)] // one linear checklist
pub async fn check_plugin(dir: &Path, wasm: &Path) -> Report {
    let mut report = Report::default();
    let manifest: Value = match std::fs::read_to_string(dir.join(crate::pack::MANIFEST_FILE))
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
    {
        Ok(m) => m,
        Err(e) => {
            report
                .errors
                .push(format!("{}: {e}", crate::pack::MANIFEST_FILE));
            return report;
        }
    };
    let problems = octipus_core::plugin_runtime::runtime_problems(&manifest);
    if !problems.is_empty() {
        report.errors.extend(problems);
        return report;
    }
    report.passed.push("manifest runtime rules hold".into());
    let plugin = match load(dir, wasm) {
        Ok(p) => p,
        Err(e) => {
            report.errors.push(e.to_string());
            return report;
        }
    };
    report
        .passed
        .push("component loads (wasi:cli/command)".into());
    let host = match FakeHost::start(Arc::new(|_| (200, json!({})))).await {
        Ok(h) => h,
        Err(e) => {
            report.errors.push(format!("fake host API: {e}"));
            return report;
        }
    };
    let limits = Limits::default();
    let listed = match plugin.list_tools(&host.grants(), &limits).await {
        Ok(t) => t,
        Err(e) => {
            report.errors.push(format!("initialize/tools/list: {e}"));
            return report;
        }
    };
    report
        .passed
        .push("initialize and tools/list answer".into());
    let mut declared: Vec<String> = manifest
        .get("tools")
        .and_then(Value::as_object)
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default();
    let providers = crate::provider::tools(&manifest);
    declared.extend(providers.iter().map(|t| (*t).to_owned()));
    let mut names: Vec<String> = listed
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    declared.sort();
    declared.dedup();
    names.sort();
    if declared == names {
        report.passed.push(format!(
            "lists exactly the declared tools ({})",
            names.join(", ")
        ));
    } else {
        report.errors.push(format!(
            "tools/list gives [{}], the manifest declares [{}]",
            names.join(", "),
            declared.join(", ")
        ));
    }
    let scopes: Vec<&str> = manifest
        .get("host")
        .and_then(Value::as_array)
        .map(|h| h.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let meta = host.meta(&scopes);
    for tool in &listed {
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            continue;
        };
        // A completion would go out to the model's host.
        if providers.contains(&name) {
            continue;
        }
        let args = fixture_args(tool.get("inputSchema").unwrap_or(&Value::Null));
        match plugin
            .call_tool(name, &args, Some(&meta), &host.grants(), &limits)
            .await
        {
            Ok(r) if r.get("isError") == Some(&Value::Bool(true)) => {
                let text = r
                    .pointer("/content/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                report
                    .warnings
                    .push(format!("tool \"{name}\" refused fixture input: {text}"));
            }
            Ok(_) => report.passed.push(format!("tool \"{name}\" dry-run ok")),
            Err(e) => report.errors.push(format!("tool \"{name}\": {e}")),
        }
    }
    report
}

fn load(dir: &Path, wasm: &Path) -> Result<WasmPlugin, PluginError> {
    let bytes =
        std::fs::read(wasm).map_err(|e| PluginError::Load(format!("{}: {e}", wasm.display())))?;
    WasmRuntime::new()?.load_bytes(dir, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixtures_follow_the_schema() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": { "type": "string", "enum": ["x", "y"] }, "b": { "type": "integer" },
                "c": { "type": "array", "items": { "type": "string" } }, "d": { "type": "boolean" },
                "e": { "type": "object", "properties": { "f": { "type": "string" } }, "required": ["f"] },
                "skip": { "type": "string" },
            },
            "required": ["a", "b", "c", "d", "e"],
        });
        assert_eq!(
            fixture_args(&schema),
            json!({ "a": "x", "b": 1, "c": ["test"], "d": false, "e": { "f": "test" } })
        );
        assert_eq!(fixture_args(&Value::Null), json!({}));
    }
}
