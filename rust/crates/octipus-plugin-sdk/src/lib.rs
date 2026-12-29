//! Write an Octipus plugin in Rust (decision D6, plan §5a).
//!
//! A plugin of runtime `wasm` is a `wasm32-wasip2` component whose `main` is a
//! stdio MCP server, the same protocol a `package` plugin speaks, so the host
//! treats both alike. [`serve`] runs that server: JSON-RPC lines on stdin,
//! answers on stdout, until stdin closes. Each tool call carries the host API
//! token in `_meta["octipus/host"]` ([`Host`]); [`Host::call`] reaches the
//! Octipus host API through `wasi:http`, the only network a wasm plugin has.
//!
//! ```ignore
//! use octipus_plugin_sdk::{serve, Host, ToolError};
//! use serde_json::{json, Value};
//!
//! fn main() {
//!     let tools = json!([{ "name": "hello", "description": "Say hello", "inputSchema": { "type": "object" } }]);
//!     serve("hello", "1.0.0", &tools, |name, args, host| match name {
//!         "hello" => Ok(json!({ "hello": args.get("who").cloned().unwrap_or(Value::Null) })),
//!         _ => Err(ToolError::new(format!("Unknown tool {name}"))),
//!     });
//! }
//! ```
//!
//! The pure parts ([`handle_line`], [`Host::from_meta`]) build and test on any
//! target; only the HTTP transport needs `wasm32-wasip2`.
//!
//! [`fetch`] reaches the manifest's `network` hosts, [`setting`] and
//! [`secret`] read what the admin configured, and [`provider`] serves AI
//! models (`docs/PLUGIN-PACKAGES.md#model-providers`).

pub mod provider;

use std::io::{BufRead, Write};

use serde_json::{Value, json};

/// The MCP protocol version the server answers `initialize` with (Node's plugins use the same).
pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// A refusal a tool reports back as its error text (`isError: true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    /// The text the caller sees.
    pub message: String,
    /// The host API's HTTP status, when the refusal came from it.
    pub status: Option<u16>,
    /// The host API's error `code` (e.g. `exists`), when it sent one.
    pub code: Option<String>,
}

impl ToolError {
    /// A refusal with this text.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            code: None,
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

/// The value of the declared setting `key`, if the admin set it.
#[must_use]
pub fn setting(key: &str) -> Option<String> {
    std::env::var(format!("OCTIPUS_SETTING_{}", key.to_uppercase()))
        .ok()
        .filter(|v| !v.is_empty())
}

/// The value of the declared secret `key`, if the admin set it.
#[must_use]
pub fn secret(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// The answer to a [`fetch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The first header `name` (any case).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One HTTP request to a host the manifest declares under `network` (the
/// host refuses every other one, and follows no redirect). Only in a
/// `wasm32-wasip2` build.
///
/// # Errors
/// A URL that is not `http(s)://…`, a refused or unreachable host, or no
/// transport (another target). A non-2xx answer is not an error.
pub fn fetch(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<HttpResponse, String> {
    http::request(method, url, headers, body)
}

/// The host API grant a tool call carries (`_meta["octipus/host"]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    /// The Octipus origin, e.g. `http://127.0.0.1:3000`.
    pub url: String,
    /// The short-lived bearer token of this call.
    pub token: String,
    /// The host scopes the user approved and the rules allow for this call.
    pub scopes: Vec<String>,
}

impl Host {
    /// The grant in a `tools/call`'s `params._meta`, if it carries one.
    pub fn from_meta(meta: Option<&Value>) -> Option<Self> {
        let host = meta?.get("octipus/host")?;
        Some(Self {
            url: host.get("url")?.as_str()?.trim_end_matches('/').to_owned(),
            token: host.get("token")?.as_str()?.to_owned(),
            scopes: host
                .get("scopes")
                .and_then(Value::as_array)
                .map(|s| {
                    s.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// One host API call that must succeed (`/api/plugin-host{path}`), with
    /// the same refusals as Node's plugins: a scope this call lacks, an
    /// unreachable host, a non-2xx answer (its `error` text and `code`).
    ///
    /// # Errors
    /// The refusal as a [`ToolError`].
    pub fn call(
        &self,
        scope: &str,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ToolError> {
        if !self.scopes.iter().any(|s| s == scope) {
            return Err(ToolError::new(format!(
                "This call may not use {scope} (not approved, or denied by your rules)"
            )));
        }
        let payload = body.map(Value::to_string);
        let token = format!("Bearer {}", self.token);
        let mut headers = vec![("authorization", token.as_str())];
        if payload.is_some() {
            headers.push(("content-type", "application/json"));
        }
        let url = format!("{}/api/plugin-host{path}", self.url);
        let answer = fetch(
            method,
            &url,
            &headers,
            payload.as_deref().map(str::as_bytes),
        )
        .map_err(|e| ToolError::new(format!("The Octipus host API could not be reached: {e}")))?;
        let (status, raw) = (answer.status, answer.body);
        let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
            let text = String::from_utf8_lossy(&raw);
            json!({ "error": text.chars().take(500).collect::<String>() })
        });
        if (200..300).contains(&status) {
            return Ok(parsed);
        }
        Err(ToolError {
            message: parsed
                .get("error")
                .and_then(Value::as_str)
                .map_or_else(|| format!("The host API answered {status}"), str::to_owned),
            status: Some(status),
            code: parsed
                .get("code")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// A host API call when the tool call carries no grant: Node's refusal text.
///
/// # Errors
/// Always, when `host` is `None`.
pub fn require_host(host: Option<&Host>) -> Result<&Host, ToolError> {
    host.ok_or_else(|| {
        ToolError::new(
            "This call carries no host API token: the plugin's host scopes are not approved, or your rules deny them",
        )
    })
}

/// Run the stdio MCP server until stdin closes. `handler(tool, arguments,
/// host)` answers one `tools/call`: `Ok` with a string is sent as is, any
/// other value as its JSON text; `Err` is sent with `isError: true`.
pub fn serve<F>(name: &str, version: &str, tools: &Value, handler: F)
where
    F: Fn(&str, &Value, Option<&Host>) -> Result<Value, ToolError>,
{
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if let Some(answer) = handle_line(name, version, tools, &handler, &line) {
            // A closed stdout ends the session: nobody reads the answers any more.
            if writeln!(stdout, "{answer}")
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
        }
    }
}

/// The answer to one JSON-RPC line, or `None` for a notification or a blank line.
pub fn handle_line<F>(
    name: &str,
    version: &str,
    tools: &Value,
    handler: &F,
    line: &str,
) -> Option<Value>
where
    F: Fn(&str, &Value, Option<&Host>) -> Result<Value, ToolError>,
{
    if line.trim().is_empty() {
        return None;
    }
    let Ok(msg) = serde_json::from_str::<Value>(line) else {
        return Some(
            json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } }),
        );
    };
    let id = msg.get("id").filter(|id| !id.is_null())?.clone();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": name, "version": version },
        }),
        "tools/list" => json!({ "tools": tools }),
        "tools/call" => call_tool(handler, msg.get("params")),
        "ping" | "shutdown" => json!({}),
        other => {
            return Some(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {other}") },
            }));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn text(value: &Value) -> Value {
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn call_tool<F>(handler: &F, params: Option<&Value>) -> Value
where
    F: Fn(&str, &Value, Option<&Host>) -> Result<Value, ToolError>,
{
    let empty = json!({});
    let tool = params
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let args = params
        .and_then(|p| p.get("arguments"))
        .filter(|a| !a.is_null())
        .unwrap_or(&empty);
    let host = Host::from_meta(params.and_then(|p| p.get("_meta")));
    match handler(tool, args, host.as_ref()) {
        Ok(value) => text(&value),
        Err(err) => {
            let mut out = text(&Value::String(err.message));
            out["isError"] = Value::Bool(true);
            out
        }
    }
}

/// The `wasi:http` transport of [`fetch`].
#[cfg(target_os = "wasi")]
mod http {
    use super::HttpResponse;
    use wasi::http::outgoing_handler;
    use wasi::http::types::{Fields, Method, OutgoingBody, OutgoingRequest, Scheme};
    use wasi::io::streams::StreamError;

    /// `wasi:io` writes at most 4096 bytes per blocking call.
    const WRITE_CHUNK: usize = 4096;

    pub(super) fn request(
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, String> {
        let (scheme, rest) = url
            .split_once("://")
            .filter(|(s, _)| matches!(*s, "http" | "https"))
            .ok_or_else(|| format!("bad url {url}"))?;
        let (authority, target) = rest
            .find(['/', '?'])
            .map_or((rest, ""), |i| rest.split_at(i));
        let target = if target.starts_with('/') {
            target.to_owned()
        } else {
            format!("/{target}")
        };
        let headers: Vec<(String, Vec<u8>)> = headers
            .iter()
            .map(|(n, v)| ((*n).to_owned(), v.as_bytes().to_vec()))
            .collect();
        let fields = Fields::from_list(&headers).map_err(|e| format!("{e:?}"))?;
        let req = OutgoingRequest::new(fields);
        let method = match method {
            "GET" => Method::Get,
            "POST" => Method::Post,
            "PUT" => Method::Put,
            "PATCH" => Method::Patch,
            "DELETE" => Method::Delete,
            other => Method::Other(other.to_owned()),
        };
        let scheme = if scheme == "https" {
            Scheme::Https
        } else {
            Scheme::Http
        };
        let bad = |what: &str| format!("invalid request {what}");
        req.set_method(&method).map_err(|()| bad("method"))?;
        req.set_scheme(Some(&scheme)).map_err(|()| bad("scheme"))?;
        req.set_authority(Some(authority))
            .map_err(|()| bad("authority"))?;
        req.set_path_with_query(Some(&target))
            .map_err(|()| bad("path"))?;
        let out_body = req.body().map_err(|()| bad("body"))?;
        // Send first, then stream the body: the host buffers only a chunk
        // before the request is on its way.
        let pending = outgoing_handler::handle(req, None).map_err(|e| format!("{e:?}"))?;
        if let Some(body) = body {
            let stream = out_body.write().map_err(|()| bad("body stream"))?;
            for chunk in body.chunks(WRITE_CHUNK) {
                stream
                    .blocking_write_and_flush(chunk)
                    .map_err(|e| format!("{e:?}"))?;
            }
        }
        OutgoingBody::finish(out_body, None).map_err(|e| format!("{e:?}"))?;
        pending.subscribe().block();
        let response = pending
            .get()
            .ok_or("no response")?
            .map_err(|()| "response taken twice".to_owned())?
            .map_err(|e| format!("{e:?}"))?;
        let status = response.status();
        let headers = response
            .headers()
            .entries()
            .into_iter()
            .map(|(n, v)| {
                (
                    n.to_ascii_lowercase(),
                    String::from_utf8_lossy(&v).into_owned(),
                )
            })
            .collect();
        let incoming = response.consume().map_err(|()| "no response body")?;
        let stream = incoming.stream().map_err(|()| "no response stream")?;
        let mut raw = Vec::new();
        loop {
            match stream.blocking_read(64 * 1024) {
                Ok(chunk) => raw.extend_from_slice(&chunk),
                Err(StreamError::Closed) => break,
                Err(e) => return Err(format!("{e:?}")),
            }
        }
        Ok(HttpResponse {
            status,
            headers,
            body: raw,
        })
    }
}

/// Off `wasm32-wasip2` there is no transport: the host API is reached only
/// from inside the component, under the host's `wasi:http` rules.
#[cfg(not(target_os = "wasi"))]
mod http {
    use super::HttpResponse;

    #[allow(clippy::unnecessary_wraps)]
    pub(super) fn request(
        _method: &str,
        _url: &str,
        _headers: &[(&str, &str)],
        _body: Option<&[u8]>,
    ) -> Result<HttpResponse, String> {
        Err("HTTP is only reachable from a wasm32-wasip2 build".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo(tool: &str, args: &Value, host: Option<&Host>) -> Result<Value, ToolError> {
        match tool {
            "echo" => Ok(json!({ "args": args, "host": host.map(|h| h.scopes.clone()) })),
            "text" => Ok(Value::String("plain".into())),
            _ => Err(ToolError::new(format!("Unknown tool {tool}"))),
        }
    }

    fn answer(line: &str) -> Option<Value> {
        handle_line("t", "1.0.0", &json!([{ "name": "echo" }]), &echo, line)
    }

    #[test]
    fn protocol() {
        let init = answer(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#).unwrap();
        assert_eq!(
            init["result"]["serverInfo"],
            json!({ "name": "t", "version": "1.0.0" })
        );
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL_VERSION);
        let list = answer(r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#).unwrap();
        assert_eq!(list["id"], "a");
        assert_eq!(list["result"]["tools"][0]["name"], "echo");
        assert!(answer(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        assert!(answer("   ").is_none());
        assert_eq!(answer("{nope").unwrap()["error"]["code"], -32700);
        assert_eq!(
            answer(r#"{"id":2,"method":"x/y"}"#).unwrap()["error"]["message"],
            "Method not found: x/y"
        );
        assert_eq!(
            answer(r#"{"id":3,"method":"ping"}"#).unwrap()["result"],
            json!({})
        );
    }

    #[test]
    fn tool_calls() {
        let meta = r#"{"octipus/host":{"url":"http://h:1/","token":"t","scopes":["notes:write"]}}"#;
        let call = answer(&format!(
            r#"{{"id":4,"method":"tools/call","params":{{"name":"echo","arguments":{{"b":1,"a":2}},"_meta":{meta}}}}}"#
        ))
        .unwrap();
        // Key order is kept (preserve_order), as JSON.stringify in Node's plugins.
        assert_eq!(
            call["result"]["content"][0]["text"],
            r#"{"args":{"b":1,"a":2},"host":["notes:write"]}"#
        );
        let plain = answer(r#"{"id":5,"method":"tools/call","params":{"name":"text"}}"#).unwrap();
        assert_eq!(plain["result"]["content"][0]["text"], "plain");
        let bad = answer(r#"{"id":6,"method":"tools/call","params":{"name":"zz"}}"#).unwrap();
        assert_eq!(bad["result"]["isError"], true);
        assert_eq!(bad["result"]["content"][0]["text"], "Unknown tool zz");
    }

    #[test]
    fn host_grant() {
        let meta =
            json!({ "octipus/host": { "url": "http://h:1/", "token": "tok", "scopes": ["a", 1] } });
        let host = Host::from_meta(Some(&meta)).unwrap();
        assert_eq!(host.url, "http://h:1");
        assert_eq!(host.scopes, vec!["a".to_owned()]);
        assert!(Host::from_meta(Some(&json!({}))).is_none());
        let refused = host.call("b", "GET", "/x", None).unwrap_err();
        assert_eq!(
            refused.message,
            "This call may not use b (not approved, or denied by your rules)"
        );
        assert!(
            require_host(None)
                .unwrap_err()
                .message
                .starts_with("This call carries no host API token")
        );
        // Off wasm the transport is absent: an unreachable host, as Node's text.
        let off = host.call("a", "GET", "/x", None).unwrap_err();
        assert!(
            off.message
                .starts_with("The Octipus host API could not be reached: ")
        );
    }
}
