//! `voice` (src/tools/voice/index.ts): place a phone call and wait for its
//! end (`make_call`), or end one (`end_call`).
//!
//! The group only starts a call through the configured telephony provider
//! and reads its outcome from the call's record; what happens on the call
//! (webhooks, the restricted phone reply, the conversation) is the call
//! flow's. Provider, call manager and settings are the [`VoiceHost`]
//! (`getTelephonyProvider`, `getCallManager`, `voice.publicUrl`); they go
//! native in item 4d. `checkAvailability` is the registry's (not here).

use std::future::Future;
use std::time::Instant;

use octipus_models::js;
use serde_json::{Map, Value, json};

use crate::git::js_string;
use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, truthy};

const ID: &str = "voice";

/// The fields of Node's `CallSession` this group reads or writes.
#[derive(Debug, Clone, PartialEq)]
pub struct CallSession {
    pub id: String,
    /// The provider's id for the call (what `endCall` addresses).
    pub provider_call_id: String,
    /// `CallStatus` (`initiated`, `ringing`, `answered`, `active`, `ended`,
    /// `failed`, `busy`, `no-answer`).
    pub status: String,
    /// Epoch milliseconds.
    pub started_at: i64,
    pub answered_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub metadata: Map<String, Value>,
}

/// `InitiateCallOptions` as `make_call` fills it. `to`, `message` and `mode`
/// are the model's values as given (Node casts, it does not convert).
#[derive(Debug, Clone, PartialEq)]
pub struct CallRequest {
    pub to: Value,
    pub message: Value,
    pub mode: Value,
    pub webhook_url: String,
    /// The conversation the call is placed from; empty outside one.
    pub session_id: String,
}

/// The telephony services the group needs (see the module docs).
pub trait VoiceHost: Send + Sync {
    /// `(await getTelephonyProvider())?.name`; `None`: none configured.
    ///
    /// # Errors
    /// What the lookup throws (settings or vault failure).
    fn provider(&self) -> impl Future<Output = Result<Option<String>, String>> + Send;
    /// `settings.get('voice.publicUrl')`.
    ///
    /// # Errors
    /// What the settings read throws.
    fn public_url(&self) -> impl Future<Output = Result<Option<Value>, String>> + Send;
    /// `process.env.API_PORT`.
    fn api_port(&self) -> Option<String>;
    /// `provider.initiateCall(options)`.
    ///
    /// # Errors
    /// The provider's error message.
    fn initiate_call(
        &self,
        request: &CallRequest,
    ) -> impl Future<Output = Result<CallSession, String>> + Send;
    /// `provider.endCall(providerCallId)`.
    ///
    /// # Errors
    /// The provider's error message.
    fn end_call(&self, provider_call_id: &str) -> impl Future<Output = Result<(), String>> + Send;
    /// `callManager.create(session)`.
    fn create_call(&self, session: CallSession);
    /// `callManager.get(callId)`.
    fn call(&self, id: &str) -> Option<CallSession>;
    /// `callManager.updateStatus(callId, status)`.
    fn update_status(&self, id: &str, status: &str);
    /// `callManager.waitForEnd(callId, timeoutMs)`: the final status, the
    /// status at the timeout, or `None` for no such call. `timeout_ms` is
    /// Node's number as computed (may be `NaN` or negative).
    fn wait_for_end(
        &self,
        id: &str,
        timeout_ms: f64,
    ) -> impl Future<Output = Option<String>> + Send;
}

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "initiate_call",
        description: "Make a phone call",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "end_call",
        description: "End an active call",
        default_level: Level::Allow,
        dangerous: false,
    },
];

/// JavaScript `Number(v)`.
fn to_number(v: &Value) -> f64 {
    match v {
        Value::Object(_) => f64::NAN,
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        other => js::string_to_number(&js_string(other)).unwrap_or(f64::NAN),
    }
}

/// `Math.min((args.timeout as number) || 120, 300) * 1000`.
fn timeout_ms(v: Option<&Value>) -> f64 {
    let secs = match v {
        Some(v) if truthy(Some(v)) => to_number(v),
        _ => 120.0,
    };
    // `f64::min` drops a NaN; `Math.min` keeps it.
    if secs.is_nan() {
        f64::NAN
    } else {
        secs.min(300.0) * 1000.0
    }
}

/// `Math.round(ms / 1000)` (halves toward +∞, as JavaScript).
fn round_seconds(ms: i64) -> i64 {
    (ms + 500).div_euclid(1000)
}

/// `Array.prototype.join(' ')`: `null` joins as empty.
fn join(parts: &[&Value]) -> String {
    parts
        .iter()
        .map(|v| {
            if v.is_null() {
                String::new()
            } else {
                js_string(v)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `make_call`'s answer from the call's record once the wait is over;
/// `elapsed`: milliseconds since the wait began (a call that has not ended).
fn outcome(
    id: &str,
    to: &Value,
    final_status: &str,
    current: Option<&CallSession>,
    elapsed: i64,
) -> Value {
    // ponytail: a non-array history counts as none; Node throws
    // "history.filter is not a function" there. Only the call flow writes it.
    let history: Vec<Value> = current
        .and_then(|c| c.metadata.get("conversationHistory"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let responses: Vec<&Value> = history
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map(|m| m.get("content").unwrap_or(&Value::Null))
        .collect();
    let duration_ms = match current {
        Some(CallSession {
            ended_at: Some(end),
            started_at,
            ..
        }) => end - started_at,
        _ => elapsed,
    };

    // Picked up at some point: a call that rang out also ends.
    let answered = current.is_some_and(|c| c.answered_at.is_some())
        || final_status == "active"
        || final_status == "answered";
    let has_response = !responses.is_empty();
    let said = join(&responses);
    let summary = if !answered {
        format!(
            "Call to {} was not answered ({final_status}).",
            js_string(to)
        )
    } else if has_response {
        format!("Call answered. Recipient said: \"{said}\"")
    } else {
        "Call answered but recipient hung up without responding. Message was delivered.".into()
    };
    json!({
        "success": answered,
        "callId": id,
        "to": to,
        "status": final_status,
        "answered": answered,
        "recipientResponded": has_response,
        "recipientResponse": if has_response { Value::from(said) } else { Value::Null },
        "conversationHistory": if history.is_empty() { Value::Null } else { Value::Array(history) },
        "durationSeconds": round_seconds(duration_ms),
        "summary": summary,
    })
}

/// The `voice` tool group over a host.
pub struct Voice<H> {
    host: H,
    handlers: Vec<Handler>,
}

impl<H: VoiceHost> Voice<H> {
    #[must_use]
    pub fn new(host: H) -> Self {
        let handlers = vec![
            Handler {
                name: "make_call",
                description: "Make a phone call, deliver a message, and wait for the call to complete. Returns the full outcome including whether the recipient answered and any conversation that occurred. In \"notify\" mode, speaks a message and hangs up. In \"conversation\" mode, enables interactive voice exchange where the recipient can respond.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "to": { "type": "string", "description": "Phone number in E.164 format (e.g., +1234567890)" },
                        "message": { "type": "string", "description": "Message to speak when the call is answered" },
                        "mode": { "type": "string", "enum": ["notify", "conversation"], "description": "notify = one-way message then hangup, conversation = interactive back-and-forth" },
                        "timeout": { "type": "number", "description": "Max seconds to wait for the call to complete (default: 120)" },
                        "instructions": { "type": "string", "description": "conversation mode: who you are on this call and what it is for. Replaces the configured phone prompt for this call only." },
                    },
                    "required": ["to", "message"],
                }),
                permission_action: "initiate_call",
            },
            Handler {
                name: "end_call",
                description: "End an active phone call.",
                parameters: json!({
                    "type": "object",
                    "properties": { "call_id": { "type": "string", "description": "Call ID" } },
                    "required": ["call_id"],
                }),
                // No `permissionAction`: Node checks the tool name.
                permission_action: "end_call",
            },
        ];
        Self { host, handlers }
    }

    async fn make_call(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(provider) = self.host.provider().await.map_err(ToolError::Failed)? else {
            return Ok(json!({ "success": false, "error": "No telephony provider configured." }));
        };
        let to = args.get("to").cloned().unwrap_or(Value::Null);
        let message = args.get("message").cloned().unwrap_or(Value::Null);
        let mode = args
            .get("mode")
            .filter(|m| truthy(Some(m)))
            .cloned()
            .unwrap_or_else(|| "notify".into());
        let timeout = timeout_ms(args.get("timeout"));

        let public_url = match self.host.public_url().await.map_err(ToolError::Failed)? {
            Some(v) if truthy(Some(&v)) => js_string(&v),
            _ => {
                let port = self.host.api_port().filter(|p| !p.is_empty());
                format!("http://localhost:{}", port.as_deref().unwrap_or("3005"))
            }
        };
        let request = CallRequest {
            to: to.clone(),
            message: message.clone(),
            mode,
            webhook_url: format!("{public_url}/api/voice/webhook/{provider}"),
            session_id: ctx.session_id.clone(),
        };

        // Node's `try`: only `initiateCall` can throw past this point.
        let mut session = match self.host.initiate_call(&request).await {
            Ok(s) => s,
            Err(e) => {
                return Ok(
                    json!({ "success": false, "error": format!("Call failed: {e}"), "to": to }),
                );
            }
        };
        session
            .metadata
            .insert("pendingMessage".into(), message.clone());
        // This call's own prompt; without it the phone prompt applies (src/voice/telephony/reply.ts).
        if let Some(Value::String(i)) = args.get("instructions") {
            let i = js::trim(i);
            if !i.is_empty() {
                session
                    .metadata
                    .insert("expertPrompt".into(), i.to_owned().into());
            }
        }
        session
            .metadata
            .insert("conversationHistory".into(), json!([]));
        let id = session.id.clone();
        let initial_status = session.status.clone();
        self.host.create_call(session);

        // The webhooks update the call's status; the wait ends with the one that ends it.
        let start = Instant::now();
        let final_status = self
            .host
            .wait_for_end(&id, timeout)
            .await
            .unwrap_or(initial_status);

        let current = self.host.call(&id);
        let elapsed = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
        Ok(outcome(&id, &to, &final_status, current.as_ref(), elapsed))
    }

    async fn end_call(&self, args: &Map<String, Value>) -> Result<Value, ToolError> {
        let raw = args.get("call_id").unwrap_or(&Value::Null);
        let Some(session) = raw.as_str().and_then(|id| self.host.call(id)) else {
            return Ok(json!({ "error": format!("Call {} not found", js_string(raw)) }));
        };
        let mut warning = None;
        if self
            .host
            .provider()
            .await
            .map_err(ToolError::Failed)?
            .is_some()
        {
            // The call may already be over at the provider; it is ended here either way.
            if let Err(e) = self.host.end_call(&session.provider_call_id).await {
                warning = Some(e);
            }
        }
        self.host.update_status(&session.id, "ended");
        let mut out = json!({ "callId": session.id, "status": "ended" });
        if let Some(w) = warning.filter(|w| !w.is_empty()) {
            out["warning"] = w.into();
        }
        Ok(out)
    }
}

impl<H: VoiceHost> ToolGroup for Voice<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let rt =
            tokio::runtime::Handle::try_current().map_err(|e| ToolError::Failed(e.to_string()))?;
        match name {
            "make_call" => rt.block_on(self.make_call(args, ctx)),
            "end_call" => rt.block_on(self.end_call(args)),
            _ => Err(ToolError::Failed(format!("Unknown function {name}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_follow_javascript_coercion() {
        assert!((timeout_ms(None) - 120_000.0).abs() < f64::EPSILON);
        assert!((timeout_ms(Some(&json!(0))) - 120_000.0).abs() < f64::EPSILON);
        assert!((timeout_ms(Some(&json!("30"))) - 30_000.0).abs() < f64::EPSILON);
        assert!((timeout_ms(Some(&json!(900))) - 300_000.0).abs() < f64::EPSILON);
        assert!((timeout_ms(Some(&json!(true))) - 1000.0).abs() < f64::EPSILON);
        assert!(timeout_ms(Some(&json!("abc"))).is_nan());
        assert!(timeout_ms(Some(&json!({}))).is_nan());
        assert_eq!(round_seconds(1500), 2);
        assert_eq!(round_seconds(-1500), -1);
        assert_eq!(round_seconds(1499), 1);
    }
}
