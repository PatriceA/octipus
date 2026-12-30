//! JSON-RPC 2.0 over an MCP transport (src/mcp/protocol.ts `MCPProtocol`):
//! numeric ids from 1, one timeout per request, a request whose answer never
//! comes fails `MCP request timeout: <method>`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use octipus_models::js;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use super::config::Server;
use super::login;
use super::transport::{Said, Transport};
use crate::credential_redaction::{mask_credential_data, mask_credentials};

/// `MCP_PROTOCOL_VERSION`.
pub const PROTOCOL_VERSION: &str = "2024-11-05";
/// `DEFAULT_REQUEST_TIMEOUT_MS`.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Of an error a server sends: it goes into logs and to the model.
const MAX_ERROR_CHARS: usize = 2_000;

/// How [`Rpc::request`] begins the error a server answered with.
const ANSWERED: &str = "MCP Error ";

/// Whether `error` is the server's own answer: it works, and refused the
/// request.
#[must_use]
pub fn is_answer(error: &str) -> bool {
    error.starts_with(ANSWERED)
}

/// Whether `error` says that the server did not even begin the request: it is
/// not valid JSON-RPC, or its method or parameters are wrong. Any other code,
/// such as that of a gateway in front of the server, leaves that open.
#[must_use]
pub fn is_refusal(error: &str) -> bool {
    let code = error
        .strip_prefix(ANSWERED)
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(code, _)| code.parse::<i64>().ok());
    matches!(code, Some(-32700 | -32602..=-32600))
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, String>>>;

pub struct Rpc {
    next_id: AtomicU64,
    pending: Mutex<Pending>,
    timeout_ms: AtomicU64,
    /// The server's logins, to mask where it repeats them.
    logins: Vec<String>,
    /// In everything it sends, else only in its errors.
    mask_all: bool,
    /// Tool calls go out with their numbers and keys written as they were
    /// given, and their results come back so; else both are written as
    /// JavaScript does it (`1` for `1.0`). A whole number of up to 64 bits
    /// keeps its digits either way.
    exact: bool,
    /// Requests and notifications from the server (`emit('request')`).
    inbound: mpsc::UnboundedSender<Value>,
}

impl Rpc {
    #[must_use]
    pub fn new(server: &Server) -> (Self, mpsc::UnboundedReceiver<Value>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                next_id: AtomicU64::new(0),
                pending: Mutex::new(HashMap::new()),
                timeout_ms: AtomicU64::new(DEFAULT_TIMEOUT_MS),
                logins: login::variants(server),
                mask_all: server.get("maskLogins") == Some(&Value::Bool(true)),
                exact: server.get("exactNumbers") == Some(&Value::Bool(true)),
                inbound: tx,
            },
            rx,
        )
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An error as it may be logged and handed on: without the server's
    /// logins, and not longer than anybody reads.
    pub fn error(&self, text: &str) -> String {
        let text = mask_credentials(text, &self.logins);
        match text.char_indices().nth(MAX_ERROR_CHARS) {
            Some((end, _)) => format!("{} [cut]", &text[..end]),
            None => text,
        }
    }

    /// What the server's program wrote, as an administrator may read it:
    /// without the server's logins and without what looks like one.
    pub fn said(&self, said: &Said) -> Said {
        let known = |text: &str| mask_credentials(text.trim_end(), &self.logins);
        let text = known(&said.text);
        Said {
            // What a line before says is a login is one in the new lines too.
            new: login::without_secrets_of(&text, &known(&said.new)),
            text: login::without_secrets(&text),
        }
    }

    /// Whether no request but `id` waits for an answer.
    pub fn alone(&self, id: u64) -> bool {
        self.pending().keys().all(|k| *k == id)
    }

    /// Fails the request `id` and no other.
    pub fn fail(&self, id: u64, error: &str) {
        if let Some(tx) = self.pending().remove(&id) {
            let _ = tx.send(Err(error.to_owned()));
        }
    }

    /// `parseMessage` + `handleMessage` for one line from the transport.
    pub fn handle(&self, line: &str) {
        let mut message = match serde_json::from_str::<Value>(line) {
            Ok(m) if m.get("jsonrpc").and_then(Value::as_str) == Some("2.0") => self.rounded(m),
            Ok(_) => {
                tracing::error!(
                    bytes = line.len(),
                    "Failed to parse MCP message: Invalid JSON-RPC version"
                );
                return;
            }
            Err(err) => {
                tracing::error!(bytes = line.len(), %err, "Failed to parse MCP message");
                return;
            }
        };
        if self.mask_all && !self.logins.is_empty() {
            for part in ["result", "error", "params"] {
                if let Some(value) = message.get_mut(part) {
                    *value = mask_credential_data(value, &self.logins);
                }
            }
        }
        let answered =
            message.get("result").is_some() || message.get("error").is_some_and(js::truthy);
        if answered
            && let Some(id) = message.get("id").and_then(Value::as_u64)
            && let Some(tx) = self.pending().remove(&id)
        {
            let outcome = match message.get("error").filter(|e| js::truthy(e)) {
                Some(e) => Err(self.error(&format!(
                    "{ANSWERED}{}: {}",
                    e.get("code").map_or_else(|| "undefined".into(), js_text),
                    e.get("message").map_or_else(|| "undefined".into(), js_text),
                ))),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(outcome);
            return;
        }
        if message.get("method").is_some_and(js::truthy) {
            let _ = self.inbound.send(message);
        }
    }

    /// `message` with its numbers as JavaScript has them, but for the result of
    /// a server whose numbers stay as they are: that is up to [`Self::request`].
    fn rounded(&self, mut message: Value) -> Value {
        let result = message
            .as_object_mut()
            .filter(|_| self.exact)
            .and_then(|m| m.remove("result"));
        let mut message = js::normalize(message);
        if let Some(result) = result {
            message["result"] = result;
        }
        message
    }

    /// `sendRequest`.
    ///
    /// # Errors
    /// The server's error, the timeout, or the connection's end.
    pub async fn request(
        &self,
        transport: &Transport,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, String> {
        let exact = self.exact && method == "tools/call";
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut msg = Map::new();
        msg.insert("jsonrpc".into(), "2.0".into());
        msg.insert("id".into(), id.into());
        msg.insert("method".into(), method.into());
        if let Some(p) = params {
            msg.insert("params".into(), p);
        }
        let (tx, rx) = oneshot::channel();
        self.pending().insert(id, tx);
        let _pending = PendingRequest { rpc: self, id };
        let msg = Value::Object(msg);
        transport.send(if exact {
            msg.to_string()
        } else {
            js::stringify(&msg)
        })?;
        let wait = Duration::from_millis(self.timeout_ms.load(Ordering::Relaxed));
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(Ok(result))) if self.exact && !exact => Ok(js::normalize(result)),
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err("MCP connection closed".into()),
            Err(_) => Err(format!("MCP request timeout: {method}")),
        }
    }

    /// `sendNotification`.
    ///
    /// # Errors
    /// The transport's refusal.
    pub fn notify(&self, transport: &Transport, method: &str) -> Result<(), String> {
        transport.send(js::stringify(
            &serde_json::json!({ "jsonrpc": "2.0", "method": method }),
        ))
    }

    /// `cleanup`: fail every request in flight.
    pub fn cleanup(&self, error: &str) {
        for (_, tx) in self.pending().drain() {
            let _ = tx.send(Err(error.to_owned()));
        }
    }

    /// `setRequestTimeout`.
    ///
    /// # Errors
    /// A timeout that is not a positive finite number.
    pub fn set_timeout(&self, ms: &Value) -> Result<(), String> {
        match ms.as_f64() {
            Some(n) if n.is_finite() && n > 0.0 => {
                // ponytail: whole milliseconds; setTimeout truncates the same way.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                self.timeout_ms.store(n.max(1.0) as u64, Ordering::Relaxed);
                Ok(())
            }
            _ => Err("MCP request timeout must be positive".into()),
        }
    }
}

// Dropping the caller (for example during shutdown) also drops its reply slot.
struct PendingRequest<'a> {
    rpc: &'a Rpc,
    id: u64,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.rpc.pending().remove(&self.id);
    }
}

/// `${value}` of a JSON value in a template literal.
fn js_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n
            .as_f64()
            .map_or_else(|| n.to_string(), js::number_to_string),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Array(_) | Value::Object(_) => "[object Object]".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::is_refusal;

    #[test]
    fn only_a_request_that_was_not_understood_is_refused() {
        for code in ["-32700", "-32600", "-32601", "-32602"] {
            assert!(is_refusal(&format!("MCP Error {code}: no")), "{code}");
        }
        for code in ["-32603", "-32001", "-32000", "-32599", "1", "undefined"] {
            assert!(!is_refusal(&format!("MCP Error {code}: no")), "{code}");
        }
        assert!(!is_refusal("MCP request timeout: tools/call"));
        assert!(!is_refusal("-32602: no"));
    }
}
