//! What the install says on a phone call: the phone reply of
//! src/voice/telephony/reply.ts (`generatePhoneReply`) and the spoken lines
//! of audio-store.ts (`prepareSpokenLine`, `CallAudioStore`), served to the
//! call flow through [`telephony::FlowHost`].

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use octipus_agent::ChatModel as _;
use octipus_models::content::Content;
use octipus_models::registry::{ModelConfigRow, UsageCall};
use octipus_models::{Completion, CustomEndpoint, Dialect, Message, Provider, Request};
use serde_json::{Map, json};

use super::engines::{SpeakReq, SpeechReq};
use super::speech::{Dir, Speech};
use super::telephony::{self, FlowHost, Line, PhoneReply};
use crate::AppState;
use crate::agent_host::KeyedProvider;
use crate::routes::settings::ctx;

/// `END_CALL_MARKER`.
const END_CALL_MARKER: &str = "[END_CALL]";

/// `SPOKEN_REPLY_DIRECTIVE` (src/shared/speech-text.ts).
const SPOKEN_REPLY_DIRECTIVE: &str = "This reply is SPOKEN aloud to the person, not read. Answer the way you would say it to someone in the room: start with the answer, in short natural sentences, usually one to three. No markdown, headings, bullet lists, tables, code blocks, links or emoji, and do not read out URLs, file paths or long identifiers; say what they are instead. Write numbers, dates and units the way they are spoken. When the full answer is long or is something to look at (code, a table, a document), say the gist in a sentence or two and offer the rest in writing. Keep the language the person is speaking.";

const PHONE_SPECIFICS: &str = "You are on a live phone call. The person only hears you and has no screen: nothing can be shown or sent in writing during the call, so say what matters.";

/// `SYSTEM_USAGE_USER`.
const SYSTEM_USAGE_USER: &str = "00000000-0000-0000-0000-000000000000";

/// `phoneSystemPrompt(expertPrompt)`.
pub(crate) fn phone_system_prompt(expert: Option<&str>) -> String {
    let base = expert.map(str::trim).filter(|p| !p.is_empty()).map_or_else(
        || format!("{PHONE_SPECIFICS} {SPOKEN_REPLY_DIRECTIVE}"),
        str::to_owned,
    );
    format!(
        "{base}\n\nWhen the caller says goodbye or clearly wants to hang up, answer with a brief farewell and end your reply with the exact marker {END_CALL_MARKER}. Never say the marker in any other reply."
    )
}

/// `parsePhoneReply(raw)`.
pub(crate) fn parse_phone_reply(raw: &str) -> PhoneReply {
    PhoneReply {
        text: raw
            .split(END_CALL_MARKER)
            .collect::<String>()
            .trim()
            .to_owned(),
        end_call: raw.contains(END_CALL_MARKER),
    }
}

// ── call audio (audio-store.ts) ──────────────────────────────────────────

/// `CALL_AUDIO_TTL_MS` / `CALL_AUDIO_MAX_BYTES`.
const AUDIO_TTL: Duration = Duration::from_mins(5);
const AUDIO_MAX_BYTES: usize = 32 * 1024 * 1024;

struct Clip {
    audio: Vec<u8>,
    content_type: String,
    expires: Instant,
}

/// `CallAudioStore`: clips in insertion order (oldest first), and the bytes held.
#[derive(Default)]
struct AudioStore {
    clips: Vec<(String, Clip)>,
    bytes: usize,
}

impl AudioStore {
    fn sweep(&mut self, now: Instant) {
        let bytes = &mut self.bytes;
        self.clips.retain(|(_, c)| {
            let keep = c.expires > now;
            if !keep {
                *bytes -= c.audio.len();
            }
            keep
        });
    }

    fn put(
        &mut self,
        audio: Vec<u8>,
        content_type: String,
        now: Instant,
    ) -> Result<String, String> {
        if audio.len() > AUDIO_MAX_BYTES {
            return Err(format!(
                "A {}-byte clip is larger than the call audio store ({AUDIO_MAX_BYTES} bytes).",
                audio.len()
            ));
        }
        self.sweep(now);
        while self.bytes + audio.len() > AUDIO_MAX_BYTES && !self.clips.is_empty() {
            let (_, old) = self.clips.remove(0);
            self.bytes -= old.audio.len();
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        self.bytes += audio.len();
        self.clips.push((
            id.clone(),
            Clip {
                audio,
                content_type,
                expires: now + AUDIO_TTL,
            },
        ));
        Ok(id)
    }

    fn get(&mut self, id: &str, now: Instant) -> Option<(Vec<u8>, String)> {
        self.sweep(now);
        self.clips
            .iter()
            .find(|(i, _)| i == id)
            .map(|(_, c)| (c.audio.clone(), c.content_type.clone()))
    }

    fn remaining(&self, id: &str, now: Instant) -> Duration {
        self.clips
            .iter()
            .find(|(i, _)| i == id)
            .map_or(Duration::ZERO, |(_, c)| {
                c.expires.saturating_duration_since(now)
            })
    }
}

static AUDIO: LazyLock<Mutex<AudioStore>> = LazyLock::new(Mutex::default);
/// Stock lines already spoken: text → clip id.
static STOCK: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

fn audio() -> std::sync::MutexGuard<'static, AudioStore> {
    AUDIO.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `GET /api/voice/webhook/audio/{id}`: the clip, or none.
pub(crate) fn call_audio(id: &str) -> Option<(Vec<u8>, String)> {
    let valid = id.len() == 32 && id.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
    valid.then(|| audio().get(id, Instant::now())).flatten()
}

// ── the host ─────────────────────────────────────────────────────────────

/// One call's turns run one after the other (`turnQueue`).
static TURNS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

/// The install as the call flow sees it.
pub(crate) struct Host<'a> {
    pub(crate) state: &'a Arc<AppState>,
    /// `audioBase`: where the carrier fetches spoken lines; none without a public URL.
    pub(crate) audio_base: Option<String>,
}

impl Host<'_> {
    /// `prepareSpokenLine(text, audioBase, stock)`.
    async fn spoken_line(&self, call_id: &str, text: &str, stock: bool) -> Line {
        let spoken = super::speech_text::for_speech(text);
        let line = Line {
            text: if spoken.is_empty() {
                text.trim().to_owned()
            } else {
                spoken
            },
            audio_url: None,
        };
        let Some(base) = self.audio_base.as_deref().filter(|_| !line.text.is_empty()) else {
            return line;
        };
        let base = base.trim_end_matches('/');
        let Ok(sp) = Speech::new(self.state) else {
            return line;
        };
        let session = telephony::session_of(call_id).filter(|_| !stock);
        let req = SpeechReq {
            session: session.as_deref(),
            allow_hosted: true,
            ..SpeechReq::default()
        };
        if !matches!(sp.pick_for(Dir::Tts, &req).await, Ok(Ok(_))) {
            return line;
        }
        let now = Instant::now();
        if stock {
            let held = STOCK
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&line.text)
                .cloned();
            if let Some(id) = held
                && audio().remaining(&id, now) > AUDIO_TTL / 2
            {
                return Line {
                    audio_url: Some(format!("{base}/{id}")),
                    ..line
                };
            }
        }
        let speak = SpeakReq {
            format: Some("mp3"),
            ..SpeakReq::default()
        };
        match sp.synthesize_with_lane(&line.text, &req, &speak).await {
            Ok(Ok(s)) if matches!(s.format.as_str(), "mp3" | "wav") => {
                match audio().put(s.audio, s.content_type, Instant::now()) {
                    Ok(id) => {
                        if stock {
                            STOCK
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .insert(line.text.clone(), id.clone());
                        }
                        Line {
                            audio_url: Some(format!("{base}/{id}")),
                            ..line
                        }
                    }
                    Err(err) => {
                        tracing::error!(%err, "Phone line could not be synthesised; the carrier voice speaks it");
                        line
                    }
                }
            }
            Ok(Ok(s)) => {
                tracing::warn!(model = %s.model, format = %s.format, "The Speech engine writes neither mp3 nor wav; the carrier voice speaks this call");
                line
            }
            Ok(Err(err)) => {
                tracing::error!(
                    ?err,
                    "Phone line could not be synthesised; the carrier voice speaks it"
                );
                line
            }
            Err(err) => {
                tracing::error!(%err, "Phone line could not be synthesised; the carrier voice speaks it");
                line
            }
        }
    }

    /// `generatePhoneReply(call, transcript)`.
    async fn phone_reply(&self, call_id: &str, speech: &str) -> Result<PhoneReply, String> {
        let gate = TURNS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(call_id.to_owned())
            .or_default()
            .clone();
        let _turn = gate.lock().await;
        telephony::record_turn(call_id, "user", speech);
        let started = Instant::now();
        let sp = Speech::new(self.state).map_err(|e| e.to_string())?;
        let (row, model, request) = phone_completion(self.state, &sp, call_id).await?;
        let result = model.complete(&request).await?;
        record_chat_usage(&sp, &row, &result).await;
        let reply = parse_phone_reply(&result.content);
        telephony::record_turn(call_id, "assistant", &reply.text);
        tracing::info!(callId = call_id, latencyMs = started.elapsed().as_millis(), model = %row.model_id, endCall = reply.end_call, "Phone reply generated");
        Ok(reply)
    }
}

/// What answers a call.
enum PhoneModel {
    Direct(Box<Provider>),
    /// A remote model over a protected conversation.
    Covered(Box<KeyedProvider>),
}

impl PhoneModel {
    async fn complete(&self, request: &Request) -> Result<Completion, String> {
        match self {
            Self::Direct(provider) => provider.complete(request).await.map_err(|e| e.to_string()),
            Self::Covered(provider) => provider.complete(request).await.map_err(|e| e.message),
        }
    }
}

/// `phoneCompletion(call)`: the model row, its provider and the request
/// over the call's history as it stands.
///
/// A call placed from, or answered in, a protected conversation is answered as
/// that conversation is: by a local model, or by a remote one that does not see
/// the names.
async fn phone_completion(
    state: &Arc<AppState>,
    sp: &Speech<'_>,
    call_id: &str,
) -> Result<(ModelConfigRow, PhoneModel, Request), String> {
    let session = telephony::session_of(call_id);
    let content = Content::of_session(session.as_deref().unwrap_or_default());
    let row = phone_model(sp).await?;
    let row =
        crate::gateway::handlers::compaction::local_row_for(state, sp, row, &content, false, None)
            .await?;
    let c = ctx(sp.state).await.map_err(|e| e.to_string())?;
    let (history, own) = telephony::conversation(call_id);
    // `callPrompt`: the call's own, else `voice.expertPrompt`.
    let configured = c
        .get("voice.expertPrompt")
        .await
        .map_err(|e| e.to_string())?
        .as_str()
        .filter(|p| !p.trim().is_empty())
        .map(str::to_owned);
    let prompt = phone_system_prompt(own.or(configured).as_deref());
    let (temperature, max_tokens) = topic_params(sp).await?;
    let mut messages = vec![Message::system(prompt)];
    messages.extend(history.into_iter().map(|(role, content)| {
        if role == "assistant" {
            Message::assistant(content, vec![])
        } else {
            Message::user(content)
        }
    }));
    let request = Request {
        model: row.model_id.clone(),
        messages,
        temperature: Some(temperature),
        max_tokens: Some(max_tokens),
        ..Request::default()
    };
    let protected = crate::protection_policy::ceiling(state, sp.db, &row, &content)
        .await
        .is_some_and(|level| level > 1);
    let model = if protected {
        PhoneModel::Covered(Box::new(KeyedProvider::new(state, row.clone(), content)))
    } else {
        PhoneModel::Direct(Box::new(provider_for(sp, &row).await?))
    };
    Ok((row, model, request))
}

/// One piece of a reply as it is written (`PhoneReplyStream`).
#[derive(Debug)]
pub(crate) enum ReplyPiece {
    Delta(String),
    /// Question `id` is put to the caller: what is asked, then how to answer
    /// it. The last of its reply.
    Question {
        id: String,
        what: String,
        how: &'static str,
    },
    /// The reply is complete; `end_call` as the marker said.
    Done {
        end_call: bool,
    },
    Failed(String),
}

/// `streamPhoneReply(call)`: the reply to the call's history, streamed with
/// the end-of-call marker taken out. Not recorded on the history: the reader
/// knows how much of it the caller heard. Dropping the receiver stops it.
pub(crate) fn stream_phone_reply(
    state: Arc<AppState>,
    call_id: String,
) -> tokio::sync::mpsc::UnboundedReceiver<ReplyPiece> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let started = Instant::now();
        let mut filter = super::media::EndCallFilter::default();
        let run = async {
            let sp = Speech::new(&state).map_err(|e| e.to_string())?;
            let (row, model, request) = phone_completion(&state, &sp, &call_id).await?;
            let mut written = |d: &str| {
                let clean = filter.push(d);
                if !clean.is_empty() {
                    let _ = tx.send(ReplyPiece::Delta(clean));
                }
            };
            let result = match &model {
                PhoneModel::Direct(provider) => {
                    let mut stream = provider.stream(&request).await.map_err(|e| e.to_string())?;
                    octipus_models::collect(&mut stream, &request, written)
                        .await
                        .map_err(|e| e.to_string())
                }
                // Whole: the names are put back once all of it is there.
                PhoneModel::Covered(_) => model
                    .complete(&request)
                    .await
                    .inspect(|done| written(&done.content)),
            };
            if let Ok(done) = &result {
                record_chat_usage(&sp, &row, done).await;
            }
            result.map(|_| row.model_id)
        };
        let piece = match run.await {
            Ok(model) => {
                let tail = filter.flush();
                if !tail.is_empty() {
                    let _ = tx.send(ReplyPiece::Delta(tail));
                }
                tracing::info!(callId = %call_id, latencyMs = started.elapsed().as_millis(), %model, endCall = filter.end_call, "Phone reply streamed");
                ReplyPiece::Done {
                    end_call: filter.end_call,
                }
            }
            Err(e) => ReplyPiece::Failed(e),
        };
        let _ = tx.send(piece);
    });
    rx
}

impl FlowHost for Host<'_> {
    fn line<'a>(&'a self, call_id: &'a str, text: &'a str, stock: bool) -> BoxFuture<'a, Line> {
        Box::pin(self.spoken_line(call_id, text, stock))
    }

    fn reply<'a>(
        &'a self,
        call_id: &'a str,
        speech: &'a str,
    ) -> BoxFuture<'a, Result<PhoneReply, String>> {
        Box::pin(self.phone_reply(call_id, speech))
    }
}

/// `phoneCompletion`'s model: the `voice` topic's install row, else the
/// install's default.
async fn phone_model(sp: &Speech<'_>) -> Result<ModelConfigRow, String> {
    if let Some(row) = sp
        .registry
        .get_model_for_topic(octipus_models::resolve::canonical_topic("voice"))
        .await
        .map_err(|e| e.to_string())?
        // A call is the chat's own agent, which no plugin model runs.
        .filter(|r| r.provider != octipus_models::registry::PLUGIN_PROVIDER)
    {
        return Ok(row);
    }
    let fallback = sp
        .registry
        .get_default_model()
        .await
        .map_err(|e| e.to_string())?
        .filter(|r| !r.model_id.is_empty())
        .ok_or("No model is bound to the voice topic, and the install has no default model.")?;
    tracing::warn!(model = %fallback.name, "No model bound to the voice topic; the default model answers the call");
    Ok(fallback)
}

/// The `voice` topic's temperature and max tokens over the phone defaults
/// (`applyTopicParamOverrides(…, getTopicConfig('voice'))`, which reads the
/// canonical row: `voice` is a retired alias of `everyday`). `real` goes
/// through `numeric` so 0.2 stays 0.2, as Node's pg parser reads it.
async fn topic_params(sp: &Speech<'_>) -> Result<(f64, u32), String> {
    let row: Option<(Option<f64>, Option<i32>)> = sqlx::query_as(
        "SELECT temperature::numeric::float8, max_tokens FROM topics_config WHERE topic = $1",
    )
    .bind(octipus_models::resolve::canonical_topic("voice"))
    .fetch_optional(sp.db)
    .await
    .map_err(|e| e.to_string())?;
    let (t, m) = row.unwrap_or_default();
    Ok((
        t.unwrap_or(0.7),
        m.and_then(|m| u32::try_from(m).ok()).unwrap_or(256),
    ))
}

/// The chat provider of an install row: a custom endpoint, or the
/// provider's preset with the row's endpoint over its default.
// ponytail: the API providers with a preset and the custom-openai/-anthropic
// rows; Vertex, the CLI agents and local engines are the agent runtime's
// provider wiring (not yet in Rust) and fail here as a reply error.
pub(crate) async fn provider_for(
    sp: &Speech<'_>,
    row: &ModelConfigRow,
) -> Result<Provider, String> {
    if row.provider == octipus_models::registry::PLUGIN_PROVIDER {
        return Err(format!(
            "Model \"{}\" is a plugin's: it answers only the lanes it is bound to, without streaming",
            row.name
        ));
    }
    let endpoint = row.endpoint.as_deref().filter(|e| !e.is_empty());
    if matches!(
        row.provider.as_str(),
        "vertex" | "litellm" | "custom-gemini"
    ) || (row.provider == "ollama" && endpoint.is_none())
    {
        return crate::routes::models::probe::chat_client(sp.state, row).await;
    }
    let custom = match row.provider.as_str() {
        "custom-openai" => Some(Dialect::OpenAi),
        "custom-anthropic" => Some(Dialect::Anthropic),
        _ => None,
    };
    let (dialect, base) = if let Some(d) = custom {
        let url = endpoint.ok_or_else(|| format!("Model \"{}\" has no endpoint URL.", row.name))?;
        (d, url.to_owned())
    } else {
        let (d, default) = Provider::preset(&row.provider).ok_or_else(|| {
            format!(
                "The {} provider cannot answer a phone call in this process yet.",
                row.provider
            )
        })?;
        (d, endpoint.unwrap_or(default).to_owned())
    };
    let key = match row.api_key_ref.as_deref().filter(|r| !r.is_empty()) {
        Some(r) => Some(
            sp.custom_key(r)
                .await
                .ok_or_else(|| format!("The key \"{r}\" of model \"{}\" is not set.", row.name))?,
        ),
        None if custom.is_some() => None,
        None => {
            let var = format!("{}_API_KEY", row.provider.to_uppercase().replace('-', "_"));
            match std::env::var(&var).ok().filter(|v| !v.is_empty()) {
                Some(k) => Some(k),
                None => sp.system_secret(&format!("{}_api_key", row.provider)).await,
            }
        }
    };
    let provider =
        Provider::new(row.provider.clone(), dialect, base, key).map_err(|e| e.to_string())?;
    Ok(match (custom, row.metadata.get("customProvider")) {
        (Some(_), Some(c)) => provider.with_custom(CustomEndpoint::from_metadata(c)),
        _ => provider,
    })
}

/// `recordProviderUsage` for the phone reply: install-funded, no requester.
async fn record_chat_usage(
    sp: &Speech<'_>,
    row: &ModelConfigRow,
    result: &octipus_models::Completion,
) {
    let u = &result.usage;
    let mut metadata = Map::new();
    metadata.insert("provider".into(), row.provider.clone().into());
    metadata.insert("actualModel".into(), result.model.clone().into());
    if let Some(id) = &result.request_id {
        metadata.insert("requestId".into(), id.clone().into());
    }
    metadata.insert("reasoningTokens".into(), u.reasoning_tokens.into());
    metadata.insert("incomplete".into(), false.into());
    metadata.insert("unattributed".into(), true.into());
    let logged = sp
        .registry
        .log_usage_with_cost(
            &UsageCall {
                user_id: SYSTEM_USAGE_USER,
                model_name: &row.name,
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                provider: Some(&row.provider),
                lookup_by_model_id: false,
            },
            octipus_models::UsageOptions {
                request_type: Some("chat".into()),
                metadata: Some(metadata),
                cached_input_tokens: u.cache_read_tokens,
                cache_creation_tokens: Some(u.cache_creation_tokens),
                reported_cost: u.reported_cost.map(|c| json!(c)),
                usage_available: Some(u.available),
                funding: Some(octipus_models::Funding::Install),
                ..Default::default()
            },
        )
        .await;
    if let Err(err) = logged {
        tracing::error!(%err, provider = %row.provider, "Usage persistence failed");
    }
}

/// `answerVoiceWebhook`'s `audioBase`: the webhook URL with its last path
/// part replaced by `/webhook/audio`, only with a public URL.
pub(crate) fn audio_base(public_base: &str, url: &str) -> Option<String> {
    static TAIL: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(r"/webhook/[^/?#]+(?:/status)?(?:[?#].*)?$").ok());
    if public_base.is_empty() {
        return None;
    }
    Some(TAIL.as_ref().map_or_else(
        || url.to_owned(),
        |r| r.replace(url, "/webhook/audio").into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_text_and_marker() {
        assert_eq!(
            parse_phone_reply("Goodbye! [END_CALL]"),
            PhoneReply {
                text: "Goodbye!".into(),
                end_call: true
            }
        );
        assert_eq!(
            parse_phone_reply(" Sure. "),
            PhoneReply {
                text: "Sure.".into(),
                end_call: false
            }
        );
        assert!(phone_system_prompt(None).starts_with(PHONE_SPECIFICS));
        assert!(phone_system_prompt(Some("  Be brief. ")).starts_with("Be brief.\n\n"));
        assert_eq!(
            audio_base("https://x", "https://x/api/voice/webhook/twilio/status?a=1").as_deref(),
            Some("https://x/api/voice/webhook/audio")
        );
        assert_eq!(audio_base("", "https://x/api/voice/webhook/twilio"), None);
    }

    #[test]
    fn audio_store_expires_and_evicts_oldest() {
        let mut store = AudioStore::default();
        let now = Instant::now();
        let half = AUDIO_MAX_BYTES / 2;
        let first = store
            .put(vec![0; half], "audio/mpeg".into(), now)
            .unwrap_or_default();
        let second = store
            .put(vec![0; half], "audio/mpeg".into(), now)
            .unwrap_or_default();
        let third = store
            .put(vec![0; 10], "audio/wav".into(), now)
            .unwrap_or_default();
        assert!(store.get(&first, now).is_none(), "oldest evicted");
        assert!(store.get(&second, now).is_some() && store.get(&third, now).is_some());
        assert!(
            store.get(&third, now + AUDIO_TTL).is_none(),
            "expired at the TTL"
        );
        assert!(
            store
                .put(vec![0; AUDIO_MAX_BYTES + 1], String::new(), now)
                .is_err()
        );
    }

    /// A call an agent places from a protected chat is worded by a local
    /// model, or not at all, and spoken by a local engine only. From a chat at
    /// level 2 a remote model answers without seeing the names.
    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn a_call_from_a_protected_chat_is_answered_as_that_chat_is() {
        use crate::protection_policy::pg_tests::{OPEN, SHUT, World};
        let w = World::start().await;
        let place = |id: &str, session: &str| {
            telephony::create_call(telephony::Call {
                id: id.into(),
                provider: "twilio".into(),
                provider_call_id: id.into(),
                direction: "outbound",
                from: String::new(),
                to: String::new(),
                status: "active",
                started_at: chrono::Utc::now().timestamp_millis(),
                answered_at: None,
                ended_at: None,
                metadata: Map::from_iter([
                    (telephony::CALLER_SESSION.to_owned(), json!(session)),
                    ("conversationHistory".to_owned(), json!([])),
                ]),
            });
        };
        place("prot-open", OPEN);
        place("prot-shut", SHUT);
        let host = Host {
            state: &w.state,
            audio_base: Some("https://x.test/audio".into()),
        };
        let say = async |call: &str, text: &str| host.phone_reply(call, text).await;
        say("prot-open", "PHONE-OPEN").await.unwrap();
        say("prot-shut", "PHONE-SHUT").await.unwrap();
        w.exec(&format!(
            "UPDATE sessions SET protection_level = 2 WHERE id = '{OPEN}'"
        ))
        .await;
        say("prot-open", "PHONE-NAMED Frau Dr. Anna Müller called")
            .await
            .unwrap();
        w.exec("UPDATE model_config SET is_enabled = false WHERE name = 'local-chat'")
            .await;
        let refused = say("prot-shut", "PHONE-NOBODY").await.unwrap_err();
        assert!(refused.contains("protection level 3"), "{refused}");
        let read = |marker: &str| w.models.readers(marker);
        assert_eq!(
            [
                "PHONE-OPEN",
                "PHONE-SHUT",
                "PHONE-NAMED",
                "Müller",
                "PHONE-NOBODY"
            ]
            .map(read),
            [
                vec!["remote-chat".to_owned()],
                vec!["local-chat".to_owned()],
                vec!["remote-chat".to_owned()],
                vec![],
                vec![]
            ]
        );

        w.exec(
            "INSERT INTO model_config (name, provider, model_id, is_enabled, topics)
             VALUES ('remote-voice', 'openai', 'tts-1', true, ARRAY['tts'])",
        )
        .await;
        let sp = Speech::new(&w.state).unwrap();
        let session = telephony::session_of("prot-shut");
        let row = w.row("remote-voice").await;
        let why = sp.refusal(&row, session.as_deref()).await.unwrap();
        assert!(why.is_some_and(|w| w.contains("protection level 3")));
        assert_eq!(sp.refusal(&row, None).await.unwrap(), None);
    }
}

#[cfg(test)]
mod plugin_model_tests {
    use super::*;
    use crate::run_protection_tests::rig;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_is_never_answered_by_a_plugin_model() {
        let rig = rig(false).await;
        rig.exec(
            "INSERT INTO model_config (name, provider, model_id, topic_roles, is_enabled)
             VALUES ('plugin/demo/m', 'plugin', 'm', '{\"everyday\":\"primary\"}', true);",
        )
        .await;
        let Ok(sp) = Speech::new(&rig.state) else {
            panic!("no speech without a database");
        };
        assert_eq!(phone_model(&sp).await.unwrap().name, "remote");
        let plugin = sp
            .registry
            .get_model_any_state("plugin/demo/m")
            .await
            .unwrap()
            .unwrap();
        let Err(refused) = provider_for(&sp, &plugin).await else {
            panic!("a provider for a plugin model");
        };
        assert!(refused.contains("is a plugin's"), "{refused}");
    }
}
