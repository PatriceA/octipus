//! Telephony (src/voice/telephony/): the carriers (Twilio, Telnyx, Plivo)
//! verify and read their webhooks and carry out what the call flow
//! (call-flow.ts) decides; the call manager keeps the calls in memory.
//!
//! Not here yet (3j-3b-7b): the phone reply and full assistant (reply.ts,
//! assistant.ts' turn loop), lines spoken by the install's engine
//! (audio-store.ts) and the media stream bridge (media-call.ts). A turn
//! fails over to the "trouble" line, lines are read by the carrier's voice.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;

// ── shared shapes (interface.ts) ────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventType {
    Incoming,
    Ringing,
    Answered,
    Speech,
    Spoken,
    Hangup,
    Other,
}

/// `TelephonyWebhookEvent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Event {
    pub(crate) kind: EventType,
    pub(crate) call_id: String,
    pub(crate) aliases: Vec<String>,
    /// `inbound` / `outbound`.
    pub(crate) direction: Option<&'static str>,
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) speech: Option<String>,
    pub(crate) status: Option<&'static str>,
    pub(crate) after: Option<&'static str>,
    pub(crate) caller_verified: bool,
}

impl Event {
    /// The event as Node's object (`undefined` fields left out), for parity.
    #[cfg(test)]
    pub(crate) fn to_json(&self) -> Value {
        let kind = match self.kind {
            EventType::Incoming => "incoming",
            EventType::Ringing => "ringing",
            EventType::Answered => "answered",
            EventType::Speech => "speech",
            EventType::Spoken => "spoken",
            EventType::Hangup => "hangup",
            EventType::Other => "other",
        };
        let mut m = Map::new();
        m.insert("type".into(), kind.into());
        m.insert("callId".into(), self.call_id.clone().into());
        m.insert("aliases".into(), self.aliases.clone().into());
        if let Some(d) = self.direction {
            m.insert("direction".into(), d.into());
        }
        m.insert("from".into(), self.from.clone().into());
        m.insert("to".into(), self.to.clone().into());
        m.insert("callerVerified".into(), self.caller_verified.into());
        if let Some(s) = &self.speech {
            m.insert("speech".into(), s.clone().into());
        }
        if let Some(s) = self.status {
            m.insert("status".into(), s.into());
        }
        if let Some(a) = self.after {
            m.insert("after".into(), a.into());
        }
        Value::Object(m)
    }

    fn of(
        call_id: String,
        direction: Option<&'static str>,
        from: String,
        to: String,
        verified: bool,
    ) -> Self {
        Self {
            kind: EventType::Other,
            call_id,
            aliases: vec![],
            direction,
            from,
            to,
            speech: None,
            status: None,
            after: None,
            caller_verified: verified,
        }
    }

    fn with(mut self, kind: EventType) -> Self {
        self.kind = kind;
        self
    }
}

/// `SpokenLine`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) text: String,
    pub(crate) audio_url: Option<String>,
}

/// `CallInstruction`.
#[derive(Clone, Debug, Default)]
pub(crate) struct Instruction {
    pub(crate) say: Option<Line>,
    /// `listen` / `hangup` / `stream`.
    pub(crate) then: &'static str,
    pub(crate) callback_url: Option<String>,
    pub(crate) stream_url: Option<String>,
    pub(crate) locale: String,
    pub(crate) reprompt: Option<(Line, Line)>,
    pub(crate) opening: bool,
}

/// `WebhookReply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) content_type: &'static str,
    pub(crate) body: String,
}

const XML: &str = "application/xml";
const XML_HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn field<'a>(fields: &'a Map<String, Value>, name: &str) -> &'a str {
    fields.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// Constant-time equality of two byte strings (Node's `timingSafeEqual`,
/// false for different lengths).
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Form fields (`URLSearchParams`), in order, repeated names kept.
fn form_pairs(body: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

// ── carriers ────────────────────────────────────────────────────────────

/// A configured carrier with its credentials.
#[derive(Clone, Debug)]
pub(crate) enum Provider {
    Twilio {
        account_sid: String,
        auth_token: String,
        /// `fromNumber`: `voice.phoneNumber`, else the vault's `<carrier>_phone_number`.
        from: String,
    },
    Telnyx {
        api_key: String,
        public_key: Option<String>,
        from: String,
        /// `telnyx_connection_id`.
        connection_id: String,
    },
    Plivo {
        auth_id: String,
        auth_token: String,
        from: String,
    },
}

impl Provider {
    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Self::Twilio { .. } => "twilio",
            Self::Telnyx { .. } => "telnyx",
            Self::Plivo { .. } => "plivo",
        }
    }

    /// `verifyWebhook(headers, body, url)` at `now_ms`.
    pub(crate) fn verify(
        &self,
        headers: &HashMap<String, String>,
        body: &str,
        url: &str,
        now_ms: i64,
    ) -> bool {
        match self {
            Self::Twilio { auth_token, .. } => twilio_verify(auth_token, headers, body, url),
            Self::Telnyx { public_key, .. } => {
                telnyx_verify(public_key.as_deref(), headers, body, now_ms)
            }
            Self::Plivo { auth_token, .. } => plivo_verify(auth_token, headers, body, url, now_ms),
        }
    }

    /// `parseWebhook(fields)`.
    pub(crate) fn parse(&self, fields: &Map<String, Value>) -> Event {
        match self {
            Self::Twilio { .. } => twilio_parse(fields),
            Self::Telnyx { .. } => telnyx_parse(fields),
            Self::Plivo { .. } => plivo_parse(fields),
        }
    }

    pub(crate) fn acknowledge(&self) -> Reply {
        match self {
            Self::Telnyx { .. } => Reply {
                content_type: "application/json",
                body: "{}".into(),
            },
            _ => Reply {
                content_type: XML,
                body: format!("{XML_HEAD}<Response></Response>"),
            },
        }
    }

    /// `acceptIncoming`: true when this webhook's reply answers the call.
    async fn accept_incoming(&self, call_id: &str) -> Result<bool, String> {
        match self {
            Self::Telnyx { .. } => {
                self.telnyx_command(call_id, "answer", json!({})).await?;
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    async fn reject_incoming(&self, call_id: &str) -> Result<Reply, String> {
        Ok(match self {
            Self::Twilio { .. } => Reply {
                content_type: XML,
                body: format!("{XML_HEAD}<Response>\n  <Reject/>\n</Response>"),
            },
            Self::Plivo { .. } => Reply {
                content_type: XML,
                body: format!("{XML_HEAD}<Response>\n  <Hangup reason=\"rejected\"/>\n</Response>"),
            },
            Self::Telnyx { .. } => {
                self.telnyx_command(call_id, "reject", json!({ "cause": "CALL_REJECTED" }))
                    .await?;
                self.acknowledge()
            }
        })
    }

    /// `instruct(providerCallId, instruction)`.
    pub(crate) async fn instruct(&self, call_id: &str, ins: &Instruction) -> Result<Reply, String> {
        match self {
            Self::Twilio { .. } => xml_instruct(ins, XmlDialect::Twilio).map(|body| Reply {
                content_type: XML,
                body,
            }),
            Self::Plivo { .. } => xml_instruct(ins, XmlDialect::Plivo).map(|body| Reply {
                content_type: XML,
                body,
            }),
            Self::Telnyx { .. } => self.telnyx_instruct(call_id, ins).await,
        }
    }

    pub(crate) async fn end_call(&self, call_id: &str) -> Result<(), String> {
        let client = http();
        let res = match self {
            Self::Twilio {
                account_sid,
                auth_token,
                ..
            } => {
                client
                    .post(format!(
                        "{TWILIO_API}/Accounts/{account_sid}/Calls/{call_id}.json"
                    ))
                    .basic_auth(account_sid, Some(auth_token))
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body("Status=completed")
                    .send()
                    .await
            }
            Self::Plivo {
                auth_id,
                auth_token,
                ..
            } => {
                client
                    .delete(format!("{PLIVO_API}/Account/{auth_id}/Call/{call_id}/"))
                    .basic_auth(auth_id, Some(auth_token))
                    .send()
                    .await
            }
            Self::Telnyx { .. } => return self.telnyx_command(call_id, "hangup", json!({})).await,
        };
        match res {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => Err(format!(
                "{} could not end call {call_id} (HTTP {})",
                if matches!(self, Self::Twilio { .. }) {
                    "Twilio"
                } else {
                    "Plivo"
                },
                r.status().as_u16()
            )),
            Err(e) => Err(e.to_string()),
        }
    }

    /// `initiateCall(options)`: the carrier's id for the new outbound call.
    pub(crate) async fn initiate_call(
        &self,
        to: &str,
        webhook_url: &str,
        timeout: Option<u32>,
    ) -> Result<(String, String, Map<String, Value>), String> {
        let client = http();
        let (name, from, res) = match self {
            Self::Twilio {
                account_sid,
                auth_token,
                from,
            } => {
                let form = {
                    let mut form = url::form_urlencoded::Serializer::new(String::new());
                    form.append_pair("To", to)
                        .append_pair("From", from)
                        .append_pair("Url", webhook_url)
                        .append_pair("Method", "POST")
                        .append_pair("StatusCallback", &format!("{webhook_url}/status"))
                        .append_pair("StatusCallbackMethod", "POST");
                    if let Some(t) = timeout {
                        form.append_pair("Timeout", &t.to_string());
                    }
                    form.finish()
                };
                let res = client
                    .post(format!("{TWILIO_API}/Accounts/{account_sid}/Calls.json"))
                    .basic_auth(account_sid, Some(auth_token))
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(form)
                    .send()
                    .await;
                ("Twilio", from, res)
            }
            Self::Telnyx {
                api_key,
                from,
                connection_id,
                ..
            } => {
                let mut body = json!({
                    "connection_id": connection_id, "to": to, "from": from,
                    "webhook_url": webhook_url, "answering_machine_detection": "disabled",
                });
                if let Some(t) = timeout {
                    body["timeout_secs"] = t.into();
                }
                let res = client
                    .post(format!("{}/calls", telnyx_base()))
                    .bearer_auth(api_key)
                    .json(&body)
                    .send()
                    .await;
                ("Telnyx", from, res)
            }
            Self::Plivo {
                auth_id,
                auth_token,
                from,
            } => {
                let mut body = json!({
                    "from": from, "to": to, "answer_url": webhook_url, "answer_method": "POST",
                    "hangup_url": format!("{webhook_url}/status"), "hangup_method": "POST",
                });
                if let Some(t) = timeout {
                    body["ring_timeout"] = t.into();
                }
                let res = client
                    .post(format!("{PLIVO_API}/Account/{auth_id}/Call/"))
                    .basic_auth(auth_id, Some(auth_token))
                    .json(&body)
                    .send()
                    .await;
                ("Plivo", from, res)
            }
        };
        let res = res.map_err(|e| e.to_string())?;
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "{name} call initiation failed ({}): {text}",
                status.as_u16()
            ));
        }
        let data: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let mut metadata = Map::new();
        let id = match self {
            Self::Twilio { .. } => data["sid"].as_str(),
            Self::Plivo { .. } => data["request_uuid"].as_str(),
            Self::Telnyx { .. } => {
                metadata.insert("sessionId".into(), data["data"]["call_session_id"].clone());
                data["data"]["call_control_id"].as_str()
            }
        };
        let id = id.ok_or("The carrier answered without a call id")?;
        Ok((id.to_owned(), from.clone(), metadata))
    }

    /// `checkHealth()`.
    pub(crate) async fn health(&self) -> Value {
        let client = http();
        match self {
            Self::Twilio {
                account_sid,
                auth_token,
                ..
            } => {
                if account_sid.is_empty() || auth_token.is_empty() {
                    return json!({ "healthy": false, "error": "Twilio credentials not configured" });
                }
                if !account_sid.starts_with("AC") || account_sid.chars().count() != 34 {
                    let head: String = account_sid.chars().take(6).collect();
                    return json!({ "healthy": false, "error": format!("Invalid Account SID format (expected \"AC\" + 32 hex chars, got \"{head}…\" length {}). Check vault secret \"twilio_account_sid\".", account_sid.chars().count()) });
                }
                if auth_token.chars().count() != 32 {
                    return json!({ "healthy": false, "error": format!("Invalid Auth Token format (expected 32 hex chars, got length {}). Check vault secret \"twilio_auth_token\".", auth_token.chars().count()) });
                }
                // ponytail: the 401/403/404 explanations and the phone number
                // auto-detection of twilio.ts come with the engine port.
                match client
                    .get(format!("{TWILIO_API}/Accounts/{account_sid}.json"))
                    .basic_auth(account_sid, Some(auth_token))
                    .send()
                    .await
                {
                    Ok(r) if r.status().is_success() => json!({ "healthy": true }),
                    Ok(r) => {
                        json!({ "healthy": false, "error": format!("HTTP {}", r.status().as_u16()) })
                    }
                    Err(e) if e.is_timeout() => {
                        json!({ "healthy": false, "error": "Connection to Twilio timed out (10s). Check network/firewall." })
                    }
                    Err(e) => json!({ "healthy": false, "error": e.to_string() }),
                }
            }
            Self::Telnyx { api_key, .. } => {
                if api_key.is_empty() {
                    return json!({ "healthy": false, "error": "Telnyx API key not configured" });
                }
                match client
                    .get(format!("{TELNYX_API}/phone_numbers"))
                    .bearer_auth(api_key)
                    .send()
                    .await
                {
                    Ok(r) if r.status().is_success() => json!({ "healthy": true }),
                    Ok(r) => {
                        json!({ "healthy": false, "error": format!("HTTP {}", r.status().as_u16()) })
                    }
                    Err(e) => json!({ "healthy": false, "error": e.to_string() }),
                }
            }
            Self::Plivo {
                auth_id,
                auth_token,
                ..
            } => {
                if auth_id.is_empty() || auth_token.is_empty() {
                    return json!({ "healthy": false, "error": "Plivo credentials not configured" });
                }
                match client
                    .get(format!("{PLIVO_API}/Account/{auth_id}/"))
                    .basic_auth(auth_id, Some(auth_token))
                    .send()
                    .await
                {
                    Ok(r) if r.status().is_success() => json!({ "healthy": true }),
                    Ok(r) => {
                        json!({ "healthy": false, "error": format!("HTTP {}", r.status().as_u16()) })
                    }
                    Err(e) => json!({ "healthy": false, "error": e.to_string() }),
                }
            }
        }
    }

    /// One Call Control command: `POST /v2/calls/{id}/actions/{action}`.
    async fn telnyx_command(&self, call_id: &str, action: &str, body: Value) -> Result<(), String> {
        let Self::Telnyx { api_key, .. } = self else {
            return Ok(());
        };
        let id: String = url::form_urlencoded::byte_serialize(call_id.as_bytes()).collect();
        let res = http()
            .post(format!(
                "{}/calls/{}/actions/{action}",
                telnyx_base(),
                id.replace('+', "%20")
            ))
            .bearer_auth(api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if res.status().is_success() {
            return Ok(());
        }
        let status = res.status().as_u16();
        let detail: String = res
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect();
        Err(format!("Telnyx {action} failed (HTTP {status}): {detail}"))
    }

    async fn telnyx_instruct(&self, call_id: &str, ins: &Instruction) -> Result<Reply, String> {
        let language = ins
            .locale
            .split('-')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        if ins.then == "stream" {
            let Some(url) = &ins.stream_url else {
                return Err("Telnyx needs a stream URL to connect a media stream.".into());
            };
            if ins.say.is_none() {
                self.telnyx_command(call_id, "streaming_start", json!({
                    "stream_url": url, "stream_track": "inbound_track", "stream_bidirectional_mode": "rtp",
                    "stream_bidirectional_codec": "PCMU", "enable_reconnect": false,
                }))
                .await?;
                return Ok(self.acknowledge());
            }
        }
        if ins.opening && ins.then == "listen" {
            self.telnyx_command(call_id, "transcription_start", json!({
                "transcription_engine": "Google",
                "transcription_engine_config": { "transcription_engine": "Google", "language": language },
                "transcription_tracks": "inbound",
            }))
            .await?;
        }
        let Some(say) = &ins.say else {
            if ins.then == "hangup" {
                self.end_call(call_id).await?;
            }
            return Ok(self.acknowledge());
        };
        let client_state = B64.encode(format!("octipus:{}", ins.then));
        if let Some(audio) = &say.audio_url {
            let wav = regex::Regex::new(r"(?i)\.wav(?:$|\?)").is_ok_and(|r| r.is_match(audio));
            self.telnyx_command(call_id, "playback_start", json!({
                "audio_url": audio, "audio_type": if wav { "wav" } else { "mp3" }, "cache_audio": false, "client_state": client_state,
            }))
            .await?;
        } else {
            let payload: Vec<u16> = say.text.encode_utf16().take(3000).collect();
            let payload = String::from_utf16_lossy(&payload);
            self.telnyx_command(call_id, "speak", json!({
                "payload": payload, "voice": speak_voice(&language), "language": ins.locale, "client_state": client_state,
            }))
            .await?;
        }
        Ok(self.acknowledge())
    }
}

const TWILIO_API: &str = "https://api.twilio.com/2010-04-01";
const PLIVO_API: &str = "https://api.plivo.com/v1";
const TELNYX_API: &str = "https://api.telnyx.com/v2";

/// The Call Control base; `OCTIPUS_TELNYX_API_BASE` points tests at a fake.
fn telnyx_base() -> String {
    std::env::var("OCTIPUS_TELNYX_API_BASE").unwrap_or_else(|_| TELNYX_API.to_owned())
}

/// `fetchWithTimeout`'s 10 s for carrier calls.
fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_default()
}

fn speak_voice(language: &str) -> &'static str {
    match language {
        "de" => "AWS.Polly.Vicki",
        "fr" => "AWS.Polly.Lea",
        "es" => "AWS.Polly.Lucia",
        "it" => "AWS.Polly.Bianca",
        "pt" => "AWS.Polly.Camila",
        "nl" => "AWS.Polly.Lotte",
        "ja" => "AWS.Polly.Mizuki",
        "ko" => "AWS.Polly.Seoyeon",
        "pl" => "AWS.Polly.Ewa",
        "sv" => "AWS.Polly.Astrid",
        "da" => "AWS.Polly.Naja",
        "ru" => "AWS.Polly.Tatyana",
        "tr" => "AWS.Polly.Filiz",
        _ => "AWS.Polly.Joanna",
    }
}

// Twilio ────────────────────────────────────────────────────────────────

fn twilio_verify(
    auth_token: &str,
    headers: &HashMap<String, String>,
    body: &str,
    url: &str,
) -> bool {
    let Some(signature) = headers.get("x-twilio-signature").filter(|s| !s.is_empty()) else {
        return false;
    };
    // Sorted parameter names; a repeated name counts with its first value
    // (`params.get(key)`) as often as it occurs.
    let pairs = form_pairs(body);
    let mut keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
    keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let mut full = url.to_owned();
    for k in keys {
        full.push_str(k);
        full.push_str(
            pairs
                .iter()
                .find(|(n, _)| n == k)
                .map_or("", |(_, v)| v.as_str()),
        );
    }
    let Ok(mut mac) = Hmac::<sha1::Sha1>::new_from_slice(auth_token.as_bytes()) else {
        return false;
    };
    mac.update(full.as_bytes());
    let expected = B64.encode(mac.finalize().into_bytes());
    same(signature.as_bytes(), expected.as_bytes())
}

fn twilio_parse(fields: &Map<String, Value>) -> Event {
    let status = field(fields, "CallStatus");
    let direction = field(fields, "Direction");
    let event = Event::of(
        field(fields, "CallSid").into(),
        (!direction.is_empty()).then(|| {
            if direction.starts_with("outbound") {
                "outbound"
            } else {
                "inbound"
            }
        }),
        field(fields, "From").into(),
        field(fields, "To").into(),
        field(fields, "StirVerstat") == "TN-Validation-Passed-A",
    );
    let speech = field(fields, "SpeechResult").trim();
    if !speech.is_empty() {
        return Event {
            speech: Some(speech.into()),
            ..event.with(EventType::Speech)
        };
    }
    let fin = match status {
        "completed" | "canceled" => Some("ended"),
        "busy" => Some("busy"),
        "no-answer" => Some("no-answer"),
        "failed" => Some("failed"),
        _ => None,
    };
    if let Some(s) = fin {
        return Event {
            status: Some(s),
            ..event.with(EventType::Hangup)
        };
    }
    match status {
        "in-progress" => event.with(EventType::Answered),
        "ringing" => {
            let k = if event.direction == Some("outbound") {
                EventType::Ringing
            } else {
                EventType::Incoming
            };
            event.with(k)
        }
        "queued" | "initiated" => event.with(EventType::Ringing),
        _ => event,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum XmlDialect {
    Twilio,
    Plivo,
}

/// The `TwiML` / Plivo XML of an instruction.
fn xml_instruct(ins: &Instruction, d: XmlDialect) -> Result<String, String> {
    let locale = escape_xml(&ins.locale);
    let line = |l: &Line| match (&l.audio_url, d) {
        (Some(u), _) => format!("<Play>{}</Play>", escape_xml(u)),
        (None, XmlDialect::Twilio) => {
            format!("<Say language=\"{locale}\">{}</Say>", escape_xml(&l.text))
        }
        (None, XmlDialect::Plivo) => format!(
            "<Speak language=\"{locale}\">{}</Speak>",
            escape_xml(&l.text)
        ),
    };
    let who = if d == XmlDialect::Twilio {
        "Twilio"
    } else {
        "Plivo"
    };
    let mut x = format!("{XML_HEAD}<Response>\n");
    match ins.then {
        "listen" => {
            let Some(cb) = &ins.callback_url else {
                return Err(format!("{who} needs a callback URL to listen for speech."));
            };
            let (open, close) = if d == XmlDialect::Twilio {
                (
                    format!(
                        "<Gather input=\"speech\" action=\"{}\" speechTimeout=\"auto\" language=\"{locale}\" enhanced=\"true\">",
                        escape_xml(cb)
                    ),
                    "</Gather>",
                )
            } else {
                (
                    format!(
                        "<GetInput action=\"{}\" method=\"POST\" inputType=\"speech\" language=\"{locale}\" executionTimeout=\"10\">",
                        escape_xml(cb)
                    ),
                    "</GetInput>",
                )
            };
            match &ins.say {
                Some(s) => {
                    let _ = writeln!(x, "  {open}\n    {}\n  {close}", line(s));
                }
                None => {
                    let _ = writeln!(x, "  {open}{close}");
                }
            }
            if let Some((still, listening)) = &ins.reprompt {
                let _ = writeln!(x, "  {}", line(still));
                let _ = writeln!(x, "  {open}\n    {}\n  {close}", line(listening));
            }
            x.push_str("  <Hangup/>\n");
        }
        "stream" => {
            let Some(url) = &ins.stream_url else {
                return Err(format!(
                    "{who} needs a stream URL to connect a media stream."
                ));
            };
            if let Some(s) = &ins.say {
                let _ = writeln!(x, "  {}", line(s));
            }
            if d == XmlDialect::Twilio {
                let _ = writeln!(
                    x,
                    "  <Connect>\n    <Stream url=\"{}\" />\n  </Connect>",
                    escape_xml(url)
                );
            } else {
                let _ = writeln!(
                    x,
                    "  <Stream bidirectional=\"true\" keepCallAlive=\"true\" contentType=\"audio/x-mulaw;rate=8000\">{}</Stream>",
                    escape_xml(url)
                );
            }
        }
        _ => {
            if let Some(s) = &ins.say {
                let _ = writeln!(x, "  {}", line(s));
            }
            x.push_str("  <Hangup/>\n");
        }
    }
    x.push_str("</Response>");
    Ok(x)
}

// Telnyx ────────────────────────────────────────────────────────────────

/// `TELNYX_WEBHOOK_TOLERANCE_SECONDS`.
const TELNYX_TOLERANCE_S: f64 = 300.0;

/// The DER prefix of an Ed25519 SPKI key (`ED25519_SPKI_PREFIX`).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

fn telnyx_verify(
    public_key: Option<&str>,
    headers: &HashMap<String, String>,
    body: &str,
    now_ms: i64,
) -> bool {
    let Some(key) = public_key.filter(|k| !k.is_empty()) else {
        tracing::warn!("Telnyx webhook refused: no telnyx_public_key configured to verify it");
        return false;
    };
    let (Some(sig), Some(ts)) = (
        headers
            .get("telnyx-signature-ed25519")
            .filter(|s| !s.is_empty()),
        headers.get("telnyx-timestamp").filter(|s| !s.is_empty()),
    ) else {
        return false;
    };
    let digits = (1..=12).contains(&ts.len()) && ts.bytes().all(|b| b.is_ascii_digit());
    #[allow(clippy::cast_precision_loss)]
    let skew = ts
        .parse::<f64>()
        .map_or(f64::INFINITY, |t| (now_ms as f64 / 1000.0 - t).abs());
    if !digits || skew > TELNYX_TOLERANCE_S {
        tracing::warn!(timestamp = %ts, "Telnyx webhook refused: timestamp outside the 300 s window");
        return false;
    }
    // A raw 32-byte key or SPKI DER, base64 (Node's `ed25519PublicKey`).
    let Some(raw) = node_base64(key).and_then(|bytes| match bytes.len() {
        32 => Some(bytes),
        44 if bytes[..12] == ED25519_SPKI_PREFIX => Some(bytes[12..].to_vec()),
        _ => None,
    }) else {
        tracing::warn!("Telnyx webhook refused: telnyx_public_key is not an Ed25519 key");
        return false;
    };
    let Some(sig) = node_base64(sig).filter(|s| s.len() == 64) else {
        return false;
    };
    let signed = format!("{ts}|{body}");
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, raw)
        .verify(signed.as_bytes(), &sig)
        .is_ok()
}

/// `Buffer.from(s, 'base64')`: lenient. Url-safe letters count, any other
/// character outside the alphabet is skipped, the first `=` ends the input,
/// a dangling final character and non-zero trailing bits are ignored.
pub(crate) fn node_base64(s: &str) -> Option<Vec<u8>> {
    const LENIENT: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    );
    // Buffer's base64 decoder consumes the low byte of each UTF-16 code unit.
    let mut clean: Vec<u8> = s
        .encode_utf16()
        .map(|unit| unit.to_le_bytes()[0])
        .take_while(|&c| c != b'=')
        .filter_map(|c| match c {
            b'-' => Some(b'+'),
            b'_' => Some(b'/'),
            c if c.is_ascii_alphanumeric() || c == b'+' || c == b'/' => Some(c),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    LENIENT.decode(&clean).ok()
}

fn telnyx_parse(fields: &Map<String, Value>) -> Event {
    let empty = Map::new();
    let data = fields
        .get("data")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let payload = data
        .get("payload")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_owned();
    let happened = text(data.get("event_type"));
    let direction = match text(payload.get("direction")).as_str() {
        "incoming" => Some("inbound"),
        "outgoing" => Some("outbound"),
        _ => None,
    };
    let event = Event::of(
        text(payload.get("call_control_id")),
        direction,
        text(payload.get("from")),
        text(payload.get("to")),
        payload
            .get("shaken_stir_attestation")
            .and_then(Value::as_str)
            == Some("A")
            && payload.get("shaken_stir_validated") == Some(&Value::Bool(true)),
    );
    match happened.as_str() {
        "call.initiated" => {
            let k = if direction == Some("outbound") {
                EventType::Ringing
            } else {
                EventType::Incoming
            };
            event.with(k)
        }
        "call.answered" => event.with(EventType::Answered),
        "call.transcription" => {
            let t = payload
                .get("transcription_data")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let speech = text(t.get("transcript")).trim().to_owned();
            if !speech.is_empty() && t.get("is_final") != Some(&Value::Bool(false)) {
                Event {
                    speech: Some(speech),
                    ..event.with(EventType::Speech)
                }
            } else {
                event
            }
        }
        "call.speak.ended" | "call.playback.ended" => {
            let after = payload
                .get("client_state")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .and_then(node_base64)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .and_then(|d| {
                    ["listen", "hangup", "stream"]
                        .into_iter()
                        .find(|a| d == format!("octipus:{a}"))
                });
            Event {
                after,
                ..event.with(EventType::Spoken)
            }
        }
        "call.hangup" => {
            let status = match text(payload.get("hangup_cause")).to_lowercase().as_str() {
                "user_busy" | "busy" => "busy",
                "timeout" | "no_answer" => "no-answer",
                "call_rejected" | "not_found" | "unspecified" => "failed",
                _ => "ended",
            };
            Event {
                status: Some(status),
                ..event.with(EventType::Hangup)
            }
        }
        _ => event,
    }
}

// Plivo ─────────────────────────────────────────────────────────────────

/// `PLIVO_NONCE_TTL_MS`.
const PLIVO_NONCE_TTL_MS: i64 = 30 * 60_000;
const MAX_NONCES: usize = 50_000;

/// Nonces seen within the window, each accepted once (`SeenNonces`), in
/// insertion (= expiry) order.
static SEEN_NONCES: LazyLock<Mutex<Vec<(String, i64)>>> = LazyLock::new(Mutex::default);

fn claim_nonce(nonce: &str, now: i64) -> bool {
    let mut seen = SEEN_NONCES.lock().unwrap_or_else(PoisonError::into_inner);
    let live = seen
        .iter()
        .position(|(_, exp)| *exp > now)
        .unwrap_or(seen.len());
    seen.drain(..live);
    if seen.len() > MAX_NONCES {
        let over = seen.len() - MAX_NONCES;
        seen.drain(..over);
    }
    if seen.iter().any(|(n, _)| n == nonce) {
        return false;
    }
    seen.push((nonce.to_owned(), now + PLIVO_NONCE_TTL_MS));
    true
}

/// `decodeURIComponent` of a path. Node throws on malformed escapes or
/// invalid UTF-8; represent that error as `None` so verification refuses it.
fn decode_path(p: &str) -> Option<String> {
    let bytes = p.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let h = p
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|h| u8::from_str_radix(h, 16).ok())?;
            out.push(h);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// `plivoV3Signature(authToken, url, params, nonce)`.
pub(crate) fn plivo_v3_signature(
    auth_token: &str,
    url: &str,
    body: &str,
    nonce: &str,
) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let sorted =
        |pairs: Vec<(String, String)>, join: &dyn Fn(&str, &str) -> String| -> Vec<String> {
            let mut keys: Vec<String> = Vec::new();
            for (k, _) in &pairs {
                if !keys.contains(k) {
                    keys.push(k.clone());
                }
            }
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            keys.iter()
                .flat_map(|k| {
                    let mut vals: Vec<&str> = pairs
                        .iter()
                        .filter(|(n, _)| n == k)
                        .map(|(_, v)| v.as_str())
                        .collect();
                    vals.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                    vals.into_iter().map(|v| join(k, v)).collect::<Vec<_>>()
                })
                .collect()
        };
    let query = sorted(u.query_pairs().into_owned().collect(), &|k, v| {
        format!("{k}={v}")
    })
    .join("&");
    let posted = sorted(form_pairs(body), &|k, v| format!("{k}{v}")).join("");
    let host = match u.port() {
        Some(p) => format!("{}:{p}", u.host_str().unwrap_or_default()),
        None => u.host_str().unwrap_or_default().to_owned(),
    };
    let mut base = format!("{}://{host}{}", u.scheme(), decode_path(u.path())?);
    if !query.is_empty() || !posted.is_empty() {
        base.push('?');
        base.push_str(&query);
    }
    if !query.is_empty() && !posted.is_empty() {
        base.push('.');
    }
    base.push_str(&posted);
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(auth_token.as_bytes()).ok()?;
    mac.update(format!("{base}.{nonce}").as_bytes());
    Some(B64.encode(mac.finalize().into_bytes()))
}

fn plivo_verify(
    auth_token: &str,
    headers: &HashMap<String, String>,
    body: &str,
    url: &str,
    now: i64,
) -> bool {
    let (Some(header), Some(nonce)) = (
        headers
            .get("x-plivo-signature-v3")
            .filter(|s| !s.is_empty()),
        headers
            .get("x-plivo-signature-v3-nonce")
            .filter(|s| !s.is_empty()),
    ) else {
        return false;
    };
    if auth_token.is_empty() {
        return false;
    }
    let Some(expected) = plivo_v3_signature(auth_token, url, body, nonce) else {
        return false;
    };
    if !header
        .split(',')
        .any(|s| same(s.trim().as_bytes(), expected.as_bytes()))
    {
        return false;
    }
    if !claim_nonce(nonce, now) {
        tracing::warn!("Plivo webhook refused: its nonce was already used (replay)");
        return false;
    }
    true
}

fn plivo_parse(fields: &Map<String, Value>) -> Event {
    let direction = match field(fields, "Direction") {
        "inbound" => Some("inbound"),
        "outbound" => Some("outbound"),
        _ => None,
    };
    let status = field(fields, "CallStatus");
    let happened = field(fields, "Event");
    let stir = {
        let s = field(fields, "StirVerification");
        if s.is_empty() {
            field(fields, "STIRVerification")
        } else {
            s
        }
    }
    .trim()
    .to_lowercase();
    let mut event = Event::of(
        field(fields, "CallUUID").into(),
        direction,
        field(fields, "From").into(),
        field(fields, "To").into(),
        stir == "verified",
    );
    event.aliases = [
        field(fields, "RequestUUID"),
        field(fields, "ALegRequestUUID"),
    ]
    .into_iter()
    .filter(|a| !a.is_empty())
    .map(str::to_owned)
    .collect();
    let speech = field(fields, "Speech").trim();
    if !speech.is_empty() {
        return Event {
            speech: Some(speech.into()),
            ..event.with(EventType::Speech)
        };
    }
    let fin = match status {
        "completed" => Some("ended"),
        "busy" => Some("busy"),
        "failed" => Some("failed"),
        "timeout" | "no-answer" => Some("no-answer"),
        _ => None,
    };
    if happened == "Hangup" || fin.is_some() {
        return Event {
            status: Some(fin.unwrap_or("ended")),
            ..event.with(EventType::Hangup)
        };
    }
    if happened == "Ring" {
        return event.with(EventType::Ringing);
    }
    if happened.is_empty() && direction == Some("inbound") && status == "ringing" {
        return event.with(EventType::Incoming);
    }
    if happened == "StartApp" {
        let k = if direction == Some("outbound") {
            EventType::Answered
        } else {
            EventType::Incoming
        };
        return event.with(k);
    }
    event
}

// ── calls (CallManager) ─────────────────────────────────────────────────

/// `ENDED_CALL_RETENTION_MS` / `STALE_CALL_MS`.
const ENDED_RETENTION_MS: i64 = 3_600_000;
const STALE_MS: i64 = 24 * 3_600_000;

/// `CallSession`, the fields this process reads.
#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub(crate) id: String,
    pub(crate) provider: String,
    pub(crate) provider_call_id: String,
    pub(crate) direction: &'static str,
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) status: &'static str,
    pub(crate) started_at: i64,
    pub(crate) answered_at: Option<i64>,
    pub(crate) ended_at: Option<i64>,
    pub(crate) metadata: Map<String, Value>,
}

fn is_final(status: &str) -> bool {
    matches!(status, "ended" | "failed" | "busy" | "no-answer")
}

static CALLS: LazyLock<Mutex<Vec<Call>>> = LazyLock::new(Mutex::default);

fn calls() -> std::sync::MutexGuard<'static, Vec<Call>> {
    CALLS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sweep(calls: &mut Vec<Call>, now: i64) {
    calls.retain(|c| match c.ended_at {
        Some(e) => now - e <= ENDED_RETENTION_MS,
        None => now - c.started_at <= STALE_MS,
    });
}

fn iso(ms: i64) -> Value {
    DateTime::<Utc>::from_timestamp_millis(ms).map_or(Value::Null, |d| {
        d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string().into()
    })
}

/// `GET /api/voice/calls`: the calls still held.
pub(crate) fn list_calls() -> Vec<Value> {
    let mut all = calls();
    sweep(&mut all, Utc::now().timestamp_millis());
    all.iter()
        .map(|c| {
            json!({
                "id": c.id, "status": c.status, "direction": c.direction, "from": c.from, "to": c.to,
                "provider": c.provider, "startedAt": iso(c.started_at),
                "answeredAt": c.answered_at.map_or(Value::Null, iso), "endedAt": c.ended_at.map_or(Value::Null, iso),
                "streaming": c.metadata.get("streaming") == Some(&Value::Bool(true)),
                "turns": c.metadata.get("conversationHistory").and_then(Value::as_array).map_or(0, Vec::len),
            })
        })
        .collect()
}

pub(crate) fn update_status(id: &str, status: &'static str) {
    let now = Utc::now().timestamp_millis();
    let mut all = calls();
    if let Some(c) = all.iter_mut().find(|c| c.id == id)
        && c.status != status
    {
        c.status = status;
        if matches!(status, "answered" | "active") && c.answered_at.is_none() {
            c.answered_at = Some(now);
        }
        if is_final(status) && c.ended_at.is_none() {
            c.ended_at = Some(now);
        }
    }
    sweep(&mut all, now);
}

/// `getByProviderCallId(id)`.
pub(crate) fn call_by_provider_id(provider_call_id: &str) -> Option<Call> {
    if provider_call_id.is_empty() {
        return None;
    }
    calls()
        .iter()
        .find(|c| c.provider_call_id == provider_call_id)
        .cloned()
}

/// `get(id)`.
pub(crate) fn call(id: &str) -> Option<Call> {
    calls().iter().find(|c| c.id == id).cloned()
}

/// `create(session)`.
pub(crate) fn create_call(call: Call) {
    let mut all = calls();
    sweep(&mut all, Utc::now().timestamp_millis());
    all.push(call);
}

/// `session.metadata[key] = value`.
pub(crate) fn set_metadata(id: &str, key: &str, value: Value) {
    if let Some(c) = calls().iter_mut().find(|c| c.id == id) {
        c.metadata.insert(key.to_owned(), value);
    }
}

/// `isFinalCallStatus`.
pub(crate) fn is_final_status(status: &str) -> bool {
    is_final(status)
}

/// The call known by `event`'s id or one of its aliases (re-keyed to the id).
fn find_call(event: &Event) -> Option<Call> {
    let mut all = calls();
    if !event.call_id.is_empty()
        && let Some(c) = all.iter().find(|c| c.provider_call_id == event.call_id)
    {
        return Some(c.clone());
    }
    for alias in &event.aliases {
        if let Some(c) = all
            .iter_mut()
            .find(|c| !alias.is_empty() && &c.provider_call_id == alias)
        {
            if !event.call_id.is_empty() {
                c.provider_call_id.clone_from(&event.call_id);
            }
            return Some(c.clone());
        }
    }
    None
}

// ── media stream tokens (voice-media-ws.ts) ─────────────────────────────

static MEDIA_TOKENS: LazyLock<Mutex<HashMap<String, (String, i64)>>> =
    LazyLock::new(Mutex::default);

/// `mintMediaStreamToken(callSid)`: one call, about two minutes.
fn mint_stream_token(call_sid: &str) -> String {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let now = Utc::now().timestamp_millis();
    let mut m = MEDIA_TOKENS.lock().unwrap_or_else(PoisonError::into_inner);
    m.retain(|_, (_, exp)| *exp > now);
    m.insert(token.clone(), (call_sid.to_owned(), now + 120_000));
    token
}

/// `redeemMediaStreamToken(token)`: the call it was minted for, once.
pub(crate) fn redeem_stream_token(token: Option<&str>) -> Option<String> {
    let token = token.filter(|t| !t.is_empty())?;
    let mut m = MEDIA_TOKENS.lock().unwrap_or_else(PoisonError::into_inner);
    let (call, exp) = m.remove(token)?;
    (exp > Utc::now().timestamp_millis()).then_some(call)
}

// ── phrases (phrases.ts) ────────────────────────────────────────────────

fn base_language(language: Option<&str>) -> String {
    let l = language.unwrap_or("en").trim().to_lowercase();
    let b = l.split(['-', '_']).next().unwrap_or_default();
    if b.is_empty() {
        "en".into()
    } else {
        b.to_owned()
    }
}

/// `phonePhrase(key, language)`.
pub(crate) fn phrase(key: &str, language: Option<&str>) -> &'static str {
    let de = base_language(language) == "de";
    match (key, de) {
        ("greeting", false) => "Hello, how can I help you?",
        ("greeting", true) => "Hallo, wie kann ich Ihnen helfen?",
        ("trouble", false) => "I had trouble processing that. Could you repeat?",
        ("trouble", true) => {
            "Das konnte ich gerade nicht verarbeiten. Können Sie es bitte wiederholen?"
        }
        ("didNotCatch", false) => "I didn't catch that.",
        ("didNotCatch", true) => "Das habe ich nicht verstanden.",
        ("stillThere", false) => "I didn't catch that. Are you still there?",
        ("stillThere", true) => "Das habe ich nicht verstanden. Sind Sie noch da?",
        ("listening", false) => "Go ahead, I'm listening.",
        ("listening", true) => "Bitte sprechen Sie, ich höre zu.",
        ("askPermission", false) => {
            "I need your permission to use {tool}. Say yes to allow it, or no."
        }
        ("askPermission", true) => {
            "Ich brauche Ihre Erlaubnis für {tool}. Sagen Sie ja, um es zu erlauben, oder nein."
        }
        ("askApproval", false) => "{question} Say yes or no.",
        ("askApproval", true) => "{question} Sagen Sie ja oder nein.",
        ("notByVoice", false) => {
            "I was asked for something I can't take on the phone, so I refused it. You can do it in the app."
        }
        ("notByVoice", true) => {
            "Ich wurde nach etwas gefragt, das am Telefon nicht geht, und habe es abgelehnt. Sie können es in der App erledigen."
        }
        ("answeredTooEarly", false) => {
            "You answered before I had finished asking, so I refused the request. Please ask me again if you want it."
        }
        ("answeredTooEarly", true) => {
            "Sie haben geantwortet, bevor ich fertig gefragt hatte, deshalb habe ich die Anfrage abgelehnt. Bitten Sie mich noch einmal darum, wenn Sie es möchten."
        }
        ("answerNotSaved", false) => "I couldn't save your answer, so I refused the request.",
        ("answerNotSaved", true) => {
            "Ich konnte Ihre Antwort nicht speichern und habe die Anfrage deshalb abgelehnt."
        }
        _ => "",
    }
}

/// `telephonyLocale(language)`.
pub(crate) fn locale(language: Option<&str>) -> String {
    let value = language
        .filter(|l| !l.is_empty())
        .unwrap_or("en")
        .trim()
        .replacen('_', "-", 1);
    let mut parts = value.split('-');
    let lang = parts.next().unwrap_or_default();
    if let Some(region) = parts.next() {
        return format!("{}-{}", lang.to_lowercase(), region.to_uppercase());
    }
    match lang.to_lowercase().as_str() {
        "de" => "de-DE",
        "fr" => "fr-FR",
        "es" => "es-ES",
        "it" => "it-IT",
        "pt" => "pt-BR",
        "nl" => "nl-NL",
        "ja" => "ja-JP",
        "ko" => "ko-KR",
        "zh" => "zh-CN",
        "pl" => "pl-PL",
        "sv" => "sv-SE",
        "da" => "da-DK",
        "ru" => "ru-RU",
        "tr" => "tr-TR",
        _ => "en-US",
    }
    .to_owned()
}

// ── the call flow (call-flow.ts) ────────────────────────────────────────

/// What the flow reads from the install.
pub(crate) struct FlowSettings {
    pub(crate) language: Option<String>,
    pub(crate) inbound_policy: Option<String>,
    pub(crate) inbound_allow_from: Vec<String>,
    pub(crate) streaming: bool,
}

/// `PhoneReply`: what is said, and whether it ends the call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PhoneReply {
    pub(crate) text: String,
    pub(crate) end_call: bool,
}

/// What the flow asks of the install (`ctx.line`, `ctx.reply`).
pub(crate) trait FlowHost: Send + Sync {
    /// `prepareSpokenLine(text, audioBase, stock)`.
    fn line<'a>(
        &'a self,
        call_id: &'a str,
        text: &'a str,
        stock: bool,
    ) -> futures_util::future::BoxFuture<'a, Line>;
    /// `generatePhoneReply(call, speech)`.
    fn reply<'a>(
        &'a self,
        call_id: &'a str,
        speech: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<PhoneReply, String>>;
}

pub(crate) struct Flow<'a> {
    /// The install's lines and replies; none: lines in the carrier's voice
    /// and no reply (every speech turn takes the failure path).
    pub(crate) host: Option<&'a dyn FlowHost>,
    pub(crate) provider: &'a Provider,
    pub(crate) callback_url: String,
    pub(crate) public_base: String,
    pub(crate) settings: FlowSettings,
    /// `findUserId(username)`: an active user's id.
    pub(crate) assistant_user: Option<String>,
}

/// `normalizeNumber`.
pub(crate) fn normalize_number(n: &str) -> String {
    let digits: String = n
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '+')
        .collect();
    match digits.strip_prefix('+') {
        Some(rest) => format!("+{}", rest.replace('+', "")),
        None => digits.replace('+', ""),
    }
}

/// `callAssistantEntries(value)`.
pub(crate) fn call_assistant_entries(value: &Value) -> Vec<(String, String)> {
    let parsed;
    let list = match value {
        Value::String(s) => {
            parsed = serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
            &parsed
        }
        v => v,
    };
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let n = e.get("number")?.as_str()?;
            let u = e.get("user")?.as_str()?;
            let number = normalize_number(n);
            (!number.is_empty() && !u.trim().is_empty()).then(|| (number, u.trim().to_owned()))
        })
        .collect()
}

/// The listed username for an inbound, carrier-verified caller (`callAssistantUser`, minus the user lookup).
pub(crate) fn listed_caller(event: &Event, entries: &[(String, String)]) -> Option<String> {
    if event.direction == Some("outbound") {
        return None;
    }
    let from = normalize_number(&event.from);
    let (_, user) = entries
        .iter()
        .find(|(n, _)| !from.is_empty() && *n == from)?;
    if !event.caller_verified {
        tracing::warn!(caller = %event.from, "Listed caller without a verified caller ID (STIR/SHAKEN A): restricted phone reply");
        return None;
    }
    Some(user.clone())
}

// ── the call's conversation (reply.ts) ──────────────────────────────────

/// `PHONE_HISTORY_LIMIT`.
const PHONE_HISTORY_LIMIT: usize = 40;

/// `recordCallerTurn` / `recordAssistantTurn` on the held call.
pub(crate) fn record_turn(call_id: &str, role: &str, text: &str) {
    if role == "assistant" && text.is_empty() {
        return;
    }
    let mut all = calls();
    let Some(c) = all.iter_mut().find(|c| c.id == call_id) else {
        return;
    };
    let history = c
        .metadata
        .entry("conversationHistory")
        .or_insert_with(|| json!([]));
    if !history.is_array() {
        *history = json!([]);
    }
    let Some(turns) = history.as_array_mut() else {
        return;
    };
    match turns.last_mut() {
        Some(prev) if role == "user" && prev["role"] == "user" => {
            let joined = format!("{} {text}", prev["content"].as_str().unwrap_or_default());
            prev["content"] = joined.into();
        }
        _ => turns.push(json!({ "role": role, "content": text })),
    }
    if turns.len() > PHONE_HISTORY_LIMIT {
        let cut = turns.len() - PHONE_HISTORY_LIMIT;
        turns.drain(..cut);
    }
}

/// What is said on the held call: the conversation the full assistant answers
/// it in, or the one whose agent placed it.
pub(crate) fn session_of(call_id: &str) -> Option<String> {
    let all = calls();
    let c = all.iter().find(|c| c.id == call_id)?;
    c.metadata
        .get("assistant")
        .and_then(|a| a["sessionId"].as_str())
        .or_else(|| c.metadata.get(CALLER_SESSION).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The conversation whose agent placed the call, in its metadata.
pub(crate) const CALLER_SESSION: &str = "callerSessionId";

/// The held call's history and own prompt (`metadata.expertPrompt`).
pub(crate) fn conversation(call_id: &str) -> (Vec<(String, String)>, Option<String>) {
    let all = calls();
    let Some(c) = all.iter().find(|c| c.id == call_id) else {
        return (vec![], None);
    };
    let history = c
        .metadata
        .get("conversationHistory")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|t| {
            (
                t["role"].as_str().unwrap_or("user").to_owned(),
                t["content"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let prompt = c
        .metadata
        .get("expertPrompt")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
        .map(str::to_owned);
    (history, prompt)
}

impl Flow<'_> {
    /// `ctx.line(text, stock)`: the host's, else the carrier's voice.
    async fn say(&self, call_id: &str, text: &str, stock: bool) -> Line {
        match self.host {
            Some(h) => h.line(call_id, text, stock).await,
            None => Self::line(text),
        }
    }

    /// A line read by the carrier's voice (`prepareSpokenLine` without an engine).
    fn line(text: &str) -> Line {
        let spoken = super::speech_text::for_speech(text);
        Line {
            text: if spoken.is_empty() {
                text.trim().to_owned()
            } else {
                spoken
            },
            audio_url: None,
        }
    }

    fn lang(&self) -> Option<&str> {
        self.settings.language.as_deref()
    }

    async fn reprompt(&self) -> (Line, Line) {
        (
            self.say("", phrase("stillThere", self.lang()), true).await,
            self.say("", phrase("listening", self.lang()), true).await,
        )
    }

    async fn listen(&self, locale: &str) -> Instruction {
        Instruction {
            then: "listen",
            callback_url: Some(self.callback_url.clone()),
            locale: locale.to_owned(),
            reprompt: Some(self.reprompt().await),
            ..Instruction::default()
        }
    }

    fn stream(&self, call: &Call, locale: &str) -> Instruction {
        let token = mint_stream_token(&call.provider_call_id);
        let base = self.public_base.trim_end_matches('/');
        let base = base
            .strip_prefix("http")
            .map_or_else(|| base.to_owned(), |rest| format!("ws{rest}"));
        Instruction {
            then: "stream",
            stream_url: Some(format!(
                "{base}/voice/media/{}?token={token}",
                self.provider.name()
            )),
            locale: locale.to_owned(),
            ..Instruction::default()
        }
    }

    /// `handleCallEvent(event, ctx)`.
    #[allow(clippy::too_many_lines)] // one match over the event kinds, as call-flow.ts
    pub(crate) async fn handle(&self, event: &Event) -> Result<Reply, String> {
        let p = self.provider;
        let call = find_call(event);
        tracing::info!(provider = p.name(), callId = ?call.as_ref().map(|c| &c.id), providerCallId = %event.call_id, "Voice webhook received");
        let loc = locale(self.lang());
        let Some(call) = call else {
            if event.kind == EventType::Incoming && !event.call_id.is_empty() {
                return self.accept_or_reject(event, &loc).await;
            }
            if matches!(event.kind, EventType::Answered | EventType::Speech) {
                tracing::warn!(provider = p.name(), providerCallId = %event.call_id, "Webhook for an unknown call; hanging up");
                return p
                    .instruct(
                        &event.call_id,
                        &Instruction {
                            then: "hangup",
                            locale: loc,
                            ..Instruction::default()
                        },
                    )
                    .await;
            }
            return Ok(p.acknowledge());
        };
        match event.kind {
            EventType::Ringing => {
                update_status(&call.id, "ringing");
                Ok(p.acknowledge())
            }
            EventType::Answered => self.opening(&call, &loc).await,
            EventType::Speech => {
                let speech = event.speech.clone().unwrap_or_default();
                tracing::info!(callId = %call.id, speech = %speech.chars().take(200).collect::<String>(), "Voice speech received");
                let listen = self.listen(&loc).await;
                let reply = match self.host {
                    Some(h) => h.reply(&call.id, &speech).await,
                    None => Err("no reply engine".into()),
                };
                let reply = match reply {
                    Ok(r) => r,
                    Err(err) => {
                        tracing::error!(callId = %call.id, %err, "Phone reply failed");
                        let say = self
                            .say(&call.id, phrase("trouble", self.lang()), true)
                            .await;
                        return p
                            .instruct(
                                &call.provider_call_id,
                                &Instruction {
                                    say: Some(say),
                                    ..listen
                                },
                            )
                            .await;
                    }
                };
                if reply.end_call {
                    let say = if reply.text.is_empty() {
                        None
                    } else {
                        Some(self.say(&call.id, &reply.text, false).await)
                    };
                    return p
                        .instruct(
                            &call.provider_call_id,
                            &Instruction {
                                say,
                                then: "hangup",
                                locale: loc.clone(),
                                ..Instruction::default()
                            },
                        )
                        .await;
                }
                let say = if reply.text.is_empty() {
                    self.say(&call.id, phrase("didNotCatch", self.lang()), true)
                        .await
                } else {
                    self.say(&call.id, &reply.text, false).await
                };
                p.instruct(
                    &call.provider_call_id,
                    &Instruction {
                        say: Some(say),
                        ..listen
                    },
                )
                .await
            }
            EventType::Spoken => {
                if event.after == Some("hangup") {
                    p.end_call(&call.provider_call_id).await?;
                }
                if event.after == Some("stream")
                    && !self.public_base.is_empty()
                    && !is_final(call.status)
                {
                    return p
                        .instruct(&call.provider_call_id, &self.stream(&call, &loc))
                        .await;
                }
                Ok(p.acknowledge())
            }
            EventType::Hangup => {
                update_status(&call.id, event.status.unwrap_or("ended"));
                Ok(p.acknowledge())
            }
            EventType::Incoming | EventType::Other => Ok(p.acknowledge()),
        }
    }

    async fn accept_or_reject(&self, event: &Event, loc: &str) -> Result<Reply, String> {
        let p = self.provider;
        let policy = self
            .settings
            .inbound_policy
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("disabled");
        if policy == "disabled"
            || (policy == "allowlist" && !self.settings.inbound_allow_from.contains(&event.from))
        {
            tracing::info!(provider = p.name(), caller = %event.from, policy, "Inbound call rejected");
            return p.reject_incoming(&event.call_id).await;
        }
        let now = Utc::now().timestamp_millis();
        let suffix: String = mint_stream_token("").chars().take(6).collect();
        let mut metadata = Map::new();
        metadata.insert("mode".into(), "conversation".into());
        metadata.insert("conversationHistory".into(), json!([]));
        metadata.insert(
            "pendingMessage".into(),
            phrase("greeting", self.lang()).into(),
        );
        if let Some(user) = &self.assistant_user {
            metadata.insert(
                "assistant".into(),
                json!({ "userId": user, "sessionId": uuid_like() }),
            );
        }
        let call = Call {
            id: format!("inbound-{now}-{suffix}"),
            provider: p.name().into(),
            provider_call_id: event.call_id.clone(),
            direction: "inbound",
            from: event.from.clone(),
            to: event.to.clone(),
            status: "ringing",
            started_at: now,
            answered_at: None,
            ended_at: None,
            metadata,
        };
        {
            let mut all = calls();
            sweep(&mut all, now);
            all.push(call.clone());
        }
        tracing::info!(callId = %call.id, provider = p.name(), policy, "Inbound call accepted");
        match p.accept_incoming(&event.call_id).await {
            Ok(true) => self.opening(&call, loc).await,
            Ok(false) => Ok(p.acknowledge()),
            Err(err) => {
                tracing::error!(%err, callId = %call.id, "Inbound call could not be answered");
                update_status(&call.id, "failed");
                Ok(p.acknowledge())
            }
        }
    }

    async fn opening(&self, call: &Call, loc: &str) -> Result<Reply, String> {
        let p = self.provider;
        update_status(&call.id, "active");
        let pending = {
            let mut all = calls();
            all.iter_mut()
                .find(|c| c.id == call.id)
                .and_then(|c| c.metadata.remove("pendingMessage"))
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default()
        };
        let conversation =
            call.metadata.get("mode").and_then(Value::as_str) == Some("conversation");
        let say = if pending.is_empty() {
            None
        } else {
            let stock = pending == phrase("greeting", self.lang());
            Some(self.say(&call.id, &pending, stock).await)
        };
        if call.direction == "inbound"
            && conversation
            && !self.public_base.is_empty()
            && self.settings.streaming
        {
            return p
                .instruct(
                    &call.provider_call_id,
                    &Instruction {
                        say,
                        opening: true,
                        ..self.stream(call, loc)
                    },
                )
                .await;
        }
        if !conversation {
            return p
                .instruct(
                    &call.provider_call_id,
                    &Instruction {
                        say,
                        then: "hangup",
                        locale: loc.to_owned(),
                        opening: true,
                        ..Instruction::default()
                    },
                )
                .await;
        }
        p.instruct(
            &call.provider_call_id,
            &Instruction {
                say,
                opening: true,
                ..self.listen(loc).await
            },
        )
        .await
    }
}

fn uuid_like() -> String {
    let t = mint_stream_token("");
    format!(
        "{}-{}-4{}-a{}-{}",
        &t[..8],
        &t[8..12],
        &t[13..16],
        &t[17..20],
        &t[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values recorded from Node 26 (`Buffer.from(s, 'base64')`
    /// as hex; `decodeURIComponent` throwing on a malformed path maps to
    /// `None`, so signature verification rejects the request).
    #[test]
    fn lenient_decoders_match_node() {
        let hex = |b: Vec<u8>| {
            b.iter().fold(String::new(), |mut s, x| {
                let _ = write!(s, "{x:02x}");
                s
            })
        };
        for (input, node) in [
            ("QUJD", "414243"),
            ("QUJDRA", "41424344"),
            ("QUJDRA==", "41424344"),
            ("QU JD\nRA", "41424344"),
            ("QUJD!RA==", "41424344"),
            ("QUJD=RA==", "414243"),
            ("QUJD==QUJD", "414243"),
            ("QUJDRA=x", "41424344"),
            ("QUJD.QUJD", "414243414243"),
            ("QUJD\u{e9}QUJD", "414243414243"),
            ("QUJD%QUJD", "414243414243"),
            ("-_-_", "fbffbf"),
            ("QUJDR", "414243"),
            ("QUJDRB", "41424344"),
            ("QR", "41"),
            ("QUJ\tD", "414243"),
            ("Q", ""),
            ("", ""),
        ] {
            assert_eq!(
                node_base64(input).map(hex).as_deref(),
                Some(node),
                "{input:?}"
            );
        }
        for (path, node) in [
            ("/a%20b", Some("/a b")),
            ("/a%2fb", Some("/a/b")),
            ("/%25", Some("/%")),
            ("/%E2%82%AC", Some("/\u{20ac}")),
            ("/a%2", None),
            ("/a%zz/b", None),
            ("/a%20%zz", None),
            ("/%41%", None),
            ("/%E2%82", None),
            ("/a%+1b", None),
        ] {
            assert_eq!(decode_path(path).as_deref(), node, "{path:?}");
        }
    }

    /// Recorded from Node 26 Buffer.from(input, "base64").
    #[test]
    fn base64_unicode_uses_low_utf16_bytes() {
        for (input, expected) in [
            ("QUJD\u{0141}RA==", vec![0x41, 0x42, 0x43, 0x01, 0x10]),
            ("QUJD😀RA==", vec![0x41, 0x42, 0x43]),
            ("QUJD\u{013d}RA==", vec![0x41, 0x42, 0x43]),
            ("\u{0151}\u{0151}==", vec![0x41]),
            ("====", vec![]),
            ("A=QQ", vec![]),
            ("QQ===RA", vec![0x41]),
        ] {
            assert_eq!(node_base64(input), Some(expected), "{input:?}");
        }
    }

    /// Recorded from Node's TelnyxProvider.parseWebhook, not only the decoder.
    #[test]
    fn telnyx_spoken_actions_use_lenient_client_state() {
        for kind in ["call.speak.ended", "call.playback.ended"] {
            for (state, expected) in [
                ("b2N0.aXB1czpsaXN0ZW4=QUJD", Some("listen")),
                ("b2N0aXB1czpoYW5ndXA=AAAA", Some("hangup")),
                ("b2N0aXB1czpzdHJlYW0", Some("stream")),
                ("=b2N0aXB1czpzdHJlYW0=", None),
                ("", None),
            ] {
                let fields = json!({"data": {"event_type": kind, "payload": {
                    "call_control_id": "qa", "client_state": state
                }}});
                let event = telnyx_parse(fields.as_object().unwrap());
                assert_eq!(event.after, expected, "{kind}: {state}");
            }
        }
    }

    /// Node's `plivoV3Signature` throws `URIError` rather than signing malformed paths.
    #[test]
    fn plivo_malformed_paths_cannot_produce_signatures() {
        for path in [
            "/a%20%zz",
            "/a%+1b",
            "/%C0%AF",
            "/%ED%A0%80",
            "/%F4%90%80%80",
        ] {
            assert_eq!(
                plivo_v3_signature(
                    "qa-public-test-key",
                    &format!("https://example.test{path}"),
                    "CallUUID=qa",
                    "qa-fixed-nonce",
                ),
                None,
                "{path}"
            );
        }
        for (path, expected) in [
            (
                "/%F0%9F%98%80",
                "OHMIbvkD3M8VNVInCIa8tD+C5cJweoTdeG9oAQnVAkE=",
            ),
            ("/a%252fb", "oSOp1CIZUEUtrG1uPzBr6M+YQMqUu4VlRU69S+XGiwQ="),
        ] {
            assert_eq!(
                plivo_v3_signature(
                    "qa-public-test-key",
                    &format!("https://example.test{path}"),
                    "CallUUID=qa",
                    "qa-fixed-nonce",
                )
                .as_deref(),
                Some(expected),
                "{path}"
            );
        }
    }

    #[test]
    fn locales_and_numbers() {
        assert_eq!(locale(Some("de")), "de-DE");
        assert_eq!(locale(Some("de_at")), "de-AT");
        assert_eq!(locale(None), "en-US");
        assert_eq!(locale(Some("xx")), "en-US");
        assert_eq!(normalize_number("+1 (415) 555-1234"), "+14155551234");
        assert_eq!(
            phrase("greeting", Some("de-DE")),
            "Hallo, wie kann ich Ihnen helfen?"
        );
    }

    #[test]
    fn plivo_nonces_are_single_use() {
        assert!(claim_nonce("n-test-1", 1_000));
        assert!(!claim_nonce("n-test-1", 2_000));
        assert!(claim_nonce("n-test-1", 1_000 + PLIVO_NONCE_TTL_MS + 1));
    }

    #[test]
    fn twiml_listen_with_reprompt() {
        let l = |t: &str| Line {
            text: t.into(),
            audio_url: None,
        };
        let ins = Instruction {
            say: Some(l("Hi & bye")),
            then: "listen",
            callback_url: Some("https://x/a?b=1&c=2".into()),
            locale: "en-US".into(),
            reprompt: Some((l("Still?"), l("Go"))),
            ..Instruction::default()
        };
        let x = xml_instruct(&ins, XmlDialect::Twilio).unwrap_or_default();
        assert!(x.contains("action=\"https://x/a?b=1&amp;c=2\""));
        assert!(x.contains("<Say language=\"en-US\">Hi &amp; bye</Say>"));
        assert!(x.ends_with("  <Hangup/>\n</Response>"));
    }

    /// Node's answers, recorded by `tests/voice_telephony_record.ts`.
    fn fixture() -> Value {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/voice_telephony_fixture.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap_or_default())
            .unwrap_or(Value::Null)
    }

    fn carrier(name: &str, public_key: Option<&str>) -> Provider {
        match name {
            "twilio" => Provider::Twilio {
                account_sid: "AC123".into(),
                auth_token: "twilio-secret".into(),
                from: String::new(),
            },
            "plivo" => Provider::Plivo {
                auth_id: "MA123".into(),
                auth_token: "plivo-secret".into(),
                from: String::new(),
            },
            _ => Provider::Telnyx {
                api_key: "KEY".into(),
                public_key: public_key.map(str::to_owned),
                from: String::new(),
                connection_id: String::new(),
            },
        }
    }

    fn str_of(v: &Value) -> &str {
        v.as_str().unwrap_or_default()
    }

    #[test]
    fn webhook_signatures_match_node() {
        let f = fixture();
        let cases = f["verify"].as_array().cloned().unwrap_or_default();
        assert!(cases.len() >= 18, "voice_telephony_fixture.json missing");
        let mut diffs = vec![];
        for c in &cases {
            let headers: HashMap<String, String> = c["headers"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| (k.clone(), str_of(v).to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            let p = carrier(str_of(&c["provider"]), c["publicKey"].as_str());
            let now = c["now"].as_i64().unwrap_or_default();
            let got = p.verify(&headers, str_of(&c["body"]), str_of(&c["url"]), now);
            if Value::Bool(got) != c["ok"] {
                diffs.push(format!("{} {}: rust {got}", c["provider"], c["label"]));
            }
        }
        assert!(diffs.is_empty(), "{diffs:#?}");
    }

    #[test]
    fn webhook_parsing_matches_node() {
        let f = fixture();
        let cases = f["parse"].as_array().cloned().unwrap_or_default();
        assert!(cases.len() >= 30, "voice_telephony_fixture.json missing");
        let mut diffs = vec![];
        for c in &cases {
            let fields = c["fields"].as_object().cloned().unwrap_or_default();
            let got = carrier(str_of(&c["provider"]), None)
                .parse(&fields)
                .to_json();
            if got != c["event"] {
                diffs.push(format!(
                    "{} {}\n  rust: {got}\n  node: {}",
                    c["provider"], c["fields"], c["event"]
                ));
            }
        }
        assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    }

    #[tokio::test]
    async fn call_flow_replies_match_node() {
        let f = fixture();
        let cases = f["flows"].as_array().cloned().unwrap_or_default();
        assert!(cases.len() >= 12, "voice_telephony_fixture.json missing");
        let token = regex::Regex::new(r"token=[0-9a-f]{32}").ok();
        let mut diffs = vec![];
        for c in &cases {
            let name = str_of(&c["provider"]);
            let p = carrier(name, None);
            let set = &c["settings"];
            let streaming = &set["voice.streaming"];
            let flow = Flow {
                host: None,
                provider: &p,
                callback_url: format!("https://octipus.example/api/voice/webhook/{name}"),
                public_base: str_of(&c["publicBase"]).to_owned(),
                settings: FlowSettings {
                    language: set["voice.language"].as_str().map(str::to_owned),
                    inbound_policy: set["voice.inboundPolicy"].as_str().map(str::to_owned),
                    inbound_allow_from: set["voice.inboundAllowFrom"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default(),
                    streaming: *streaming == Value::Bool(true) || streaming == "true",
                },
                assistant_user: None,
            };
            let steps = c["steps"].as_array().cloned().unwrap_or_default();
            let replies = c["replies"].as_array().cloned().unwrap_or_default();
            for (step, want) in steps.iter().zip(&replies) {
                let fields = step.as_object().cloned().unwrap_or_default();
                let got = match flow.handle(&p.parse(&fields)).await {
                    Ok(r) => r,
                    Err(e) => Reply {
                        content_type: "error",
                        body: e,
                    },
                };
                let body = token.as_ref().map_or_else(
                    || got.body.clone(),
                    |t| t.replace_all(&got.body, "token=TOKEN").into_owned(),
                );
                let got = json!({ "contentType": got.content_type, "body": body });
                if got != *want {
                    diffs.push(format!(
                        "{name} {} {step}\n  rust: {got}\n  node: {want}",
                        c["label"]
                    ));
                }
            }
        }
        assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    }
}

#[cfg(test)]
mod qa_tests {
    use super::*;

    #[test]
    fn stream_tokens_are_call_bound_single_use_and_reject_empty_or_expired() {
        let token = mint_stream_token("qa-call");
        assert_eq!(token.len(), 32);
        assert!(token.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(redeem_stream_token(None), None);
        assert_eq!(redeem_stream_token(Some("")), None);
        assert_eq!(redeem_stream_token(Some("missing-qa-token")), None);
        assert_eq!(
            redeem_stream_token(Some(&token)).as_deref(),
            Some("qa-call")
        );
        assert_eq!(redeem_stream_token(Some(&token)), None);
        let expired = uuid::Uuid::new_v4().to_string();
        MEDIA_TOKENS
            .lock()
            .unwrap()
            .insert(expired.clone(), ("qa-expired".into(), 0));
        assert_eq!(redeem_stream_token(Some(&expired)), None);
        assert!(!MEDIA_TOKENS.lock().unwrap().contains_key(&expired));
    }

    #[test]
    fn invalid_plivo_signature_cannot_consume_valid_requests_nonce() {
        let url = "https://example.test/voice";
        let body = "CallUUID=qa";
        let nonce = uuid::Uuid::new_v4().to_string();
        let mut headers = HashMap::from([
            ("x-plivo-signature-v3".into(), "invalid".into()),
            ("x-plivo-signature-v3-nonce".into(), nonce.clone()),
        ]);
        let now = Utc::now().timestamp_millis();
        assert!(!plivo_verify("test-only", &headers, body, url, now));
        headers.insert(
            "x-plivo-signature-v3".into(),
            plivo_v3_signature("test-only", url, body, &nonce).unwrap(),
        );
        assert!(plivo_verify("test-only", &headers, body, url, now));
        assert!(!plivo_verify("test-only", &headers, body, url, now));
    }

    #[test]
    fn call_retention_keeps_exact_boundary_and_sweeps_one_ms_past_it() {
        let now = 100_000_000;
        let make = |id: &str, started_at, ended_at| Call {
            id: id.into(),
            provider: "twilio".into(),
            provider_call_id: id.into(),
            direction: "inbound",
            from: "+1".into(),
            to: "+2".into(),
            status: "active",
            started_at,
            answered_at: None,
            ended_at,
            metadata: Map::new(),
        };
        let mut rows = vec![
            make("ended-boundary", 0, Some(now - ENDED_RETENTION_MS)),
            make("ended-old", 0, Some(now - ENDED_RETENTION_MS - 1)),
            make("active-boundary", now - STALE_MS, None),
            make("active-old", now - STALE_MS - 1, None),
        ];
        sweep(&mut rows, now);
        assert_eq!(
            rows.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["ended-boundary", "active-boundary"]
        );
        sweep(&mut rows, now + 1);
        assert!(rows.is_empty());
    }

    #[test]
    fn caller_mapping_requires_verified_inbound_identity_and_valid_entries() {
        let entries = call_assistant_entries(&json!([
            {"number": "+49 (123)", "user": " alice "},
            {"number": "", "user": "bob"}, {"number": 12, "user": "bob"},
            {"number": "+2", "user": " "}, null
        ]));
        assert_eq!(entries, [("+49123".into(), "alice".into())]);
        assert!(call_assistant_entries(&json!("broken json")).is_empty());
        assert!(call_assistant_entries(&json!({})).is_empty());
        let mut event = Event::of(
            "qa".into(),
            Some("inbound"),
            "+49 123".into(),
            "+2".into(),
            false,
        );
        assert_eq!(listed_caller(&event, &entries), None);
        event.caller_verified = true;
        assert_eq!(listed_caller(&event, &entries).as_deref(), Some("alice"));
        event.direction = Some("outbound");
        assert_eq!(listed_caller(&event, &entries), None);
        event.direction = Some("inbound");
        event.from = "+999".into();
        assert_eq!(listed_caller(&event, &entries), None);
    }
}
