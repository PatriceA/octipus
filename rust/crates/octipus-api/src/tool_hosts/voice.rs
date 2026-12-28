//! The telephony side of the `voice` tool group (`getTelephonyProvider`,
//! `getCallManager`): the carrier from the vault, the call registry of
//! `routes::voice::telephony` and a poll for the call's end.

use std::sync::{Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use octipus_tools::voice::{CallRequest, CallSession, VoiceHost};
use serde_json::Value;

use crate::AppState;
use crate::routes::voice::telephony::{self, Call, Provider};

/// The carrier of the turn, read by `provider` and used by the calls after it.
pub(crate) struct ApiVoice {
    pub(crate) state: Weak<AppState>,
    carrier: Mutex<Option<Provider>>,
}

impl ApiVoice {
    pub(crate) fn new(state: Weak<AppState>) -> Self {
        Self {
            state,
            carrier: Mutex::new(None),
        }
    }

    fn carrier(&self) -> Result<Provider, String> {
        self.carrier
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "No telephony provider configured.".to_owned())
    }
}

/// `CallStatus` as the registry stores it.
fn status_of(s: &str) -> Option<&'static str> {
    [
        "initiated",
        "ringing",
        "answered",
        "active",
        "ended",
        "failed",
        "busy",
        "no-answer",
    ]
    .into_iter()
    .find(|k| *k == s)
}

impl VoiceHost for ApiVoice {
    async fn provider(&self) -> Result<Option<String>, String> {
        let state = self.state.upgrade().ok_or("server is shutting down")?;
        let found = crate::routes::voice::tool_provider(&state).await?;
        let name = found.as_ref().map(|p| p.name().to_owned());
        *self.carrier.lock().unwrap_or_else(PoisonError::into_inner) = found;
        Ok(name)
    }

    async fn public_url(&self) -> Result<Option<Value>, String> {
        let state = self.state.upgrade().ok_or("server is shutting down")?;
        let c = crate::routes::settings::ctx(&state)
            .await
            .map_err(|e| format!("{e:?}"))?;
        c.get("voice.publicUrl")
            .await
            .map(Some)
            .map_err(|e| format!("{e:?}"))
    }

    fn api_port(&self) -> Option<String> {
        std::env::var("API_PORT").ok()
    }

    async fn initiate_call(&self, request: &CallRequest) -> Result<CallSession, String> {
        let to = request
            .to
            .as_str()
            .ok_or("The number to call must be text")?;
        let (provider_call_id, from, mut metadata) = self
            .carrier()?
            .initiate_call(to, &request.webhook_url, None)
            .await?;
        metadata.insert(
            "mode".into(),
            if request.mode.as_str() == Some("conversation") {
                "conversation"
            } else {
                "notify"
            }
            .into(),
        );
        // Its level decides which models hear, word and speak the call.
        if !request.session_id.is_empty() {
            metadata.insert(
                telephony::CALLER_SESSION.into(),
                request.session_id.clone().into(),
            );
        }
        // For `create_call`, which the tool's CallSession cannot carry.
        metadata.insert("from".into(), from.into());
        metadata.insert("to".into(), to.into());
        Ok(CallSession {
            id: format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..16]),
            provider_call_id,
            status: "initiated".into(),
            started_at: chrono::Utc::now().timestamp_millis(),
            answered_at: None,
            ended_at: None,
            metadata,
        })
    }

    async fn end_call(&self, provider_call_id: &str) -> Result<(), String> {
        self.carrier()?.end_call(provider_call_id).await
    }

    fn create_call(&self, session: CallSession) {
        let mut metadata = session.metadata;
        let mut take = |k: &str| {
            metadata
                .remove(k)
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default()
        };
        let (from, to) = (take("from"), take("to"));
        telephony::create_call(Call {
            id: session.id,
            provider: self
                .carrier()
                .map_or_else(|_| String::new(), |p| p.name().to_owned()),
            provider_call_id: session.provider_call_id,
            direction: "outbound",
            from,
            to,
            status: "initiated",
            started_at: session.started_at,
            answered_at: None,
            ended_at: None,
            metadata,
        });
    }

    fn call(&self, id: &str) -> Option<CallSession> {
        telephony::call(id).map(|c| CallSession {
            id: c.id,
            provider_call_id: c.provider_call_id,
            status: c.status.to_owned(),
            started_at: c.started_at,
            answered_at: c.answered_at,
            ended_at: c.ended_at,
            metadata: c.metadata,
        })
    }

    fn update_status(&self, id: &str, status: &str) {
        if let Some(s) = status_of(status) {
            telephony::update_status(id, s);
        }
    }

    // ponytail: polls the registry every 250 ms; a notify on status change if many calls wait.
    async fn wait_for_end(&self, id: &str, timeout_ms: f64) -> Option<String> {
        // A NaN or negative timeout is no wait; `Duration` clamps the rest.
        let wait = Duration::try_from_secs_f64(timeout_ms / 1000.0).unwrap_or_default();
        let deadline = Instant::now() + wait;
        loop {
            let status = telephony::call(id)?.status;
            if telephony::is_final_status(status) || Instant::now() >= deadline {
                return Some(status.to_owned());
            }
            tokio::time::sleep(Duration::from_millis(250).min(deadline - Instant::now())).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wait ends with the status change that ends the call, or at its timeout.
    #[tokio::test]
    async fn wait_for_end_follows_the_registry() {
        let voice = ApiVoice::new(Weak::new());
        let session = |id: &str| CallSession {
            id: id.into(),
            provider_call_id: format!("p-{id}"),
            status: "initiated".into(),
            started_at: chrono::Utc::now().timestamp_millis(),
            answered_at: None,
            ended_at: None,
            metadata: serde_json::Map::new(),
        };
        voice.create_call(session("voice-test-a"));
        voice.create_call(session("voice-test-b"));
        assert_eq!(
            voice.wait_for_end("voice-test-a", 0.0).await.as_deref(),
            Some("initiated")
        );
        assert_eq!(voice.wait_for_end("voice-test-none", 10.0).await, None);
        voice.update_status("voice-test-b", "no-answer");
        assert_eq!(
            voice.wait_for_end("voice-test-b", 5_000.0).await.as_deref(),
            Some("no-answer")
        );
    }
}
