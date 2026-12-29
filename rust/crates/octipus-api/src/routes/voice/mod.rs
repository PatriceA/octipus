//! `/api/voice/*` and the voice sockets `/voice`, `/voice/media/{provider}`,
//! dark (3j-3b-7): src/api/routes/voice.ts, src/api/voice-ws.ts and the
//! boundary of src/api/voice-media-ws.ts.
//!
//! Mounted only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `voice`: profiles,
//! engine rows and lane bindings, status and overview, install jobs, the
//! speech engines (cloud, compatible servers, local, realtime), dictation
//! and voice conversations on `/voice`, the telephony webhooks and the
//! carrier media streams.

mod assistant;
pub(crate) use assistant::PHONE_CHANNEL;
mod conversation;
pub(crate) mod engines;
mod install;
mod live;
mod local;
mod talk;
pub use local::stop_workers as stop_speech_workers;
#[cfg(test)]
mod conversation_parity;
pub(crate) mod media;
mod media_call;
#[cfg(test)]
mod media_parity;
pub(crate) mod profiles;
pub(crate) mod reply;
pub(crate) mod speech;
pub(crate) mod speech_text;
pub(crate) mod telephony;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Path, RawQuery, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, patch, post, put};
use serde_json::{Map, Value, json};

use self::speech::{Dir, Kind, Speech};
use super::settings::{Ctx, ctx};
use crate::gateway::{GatewayBackend, Outbound, PgBackend, USER_CHANGED_CLOSE_CODE, UserChanges};
use crate::pipeline::guards::admin_denied;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};
use crate::{AppState, RouteKind};

/// The `/api/voice/*` routes, mounted dark under the pipeline.
pub(crate) fn api_routes() -> Vec<(&'static str, MethodRouter<Arc<AppState>>)> {
    let routes = vec![
        ("/api/voice/transcribe", post(transcribe)),
        ("/api/voice/speak", post(speak)),
        ("/api/voice/voices", get(voices)),
        ("/api/voice/profiles/active", post(set_active_profile)),
        (
            "/api/voice/profiles/{name}",
            put(put_profile).delete(delete_profile),
        ),
        ("/api/voice/profiles/{name}/clip", get(profile_clip)),
        ("/api/voice/status", get(status)),
        ("/api/voice/engines", get(engines)),
        ("/api/voice/engines/use", post(use_engine)),
        ("/api/voice/engines/server", post(use_server)),
        ("/api/voice/engines/install", post(install_engine)),
        (
            "/api/voice/engines/{name}",
            patch(patch_engine).delete(delete_engine),
        ),
        ("/api/voice/webhook/audio/{id}", get(webhook_audio)),
        ("/api/voice/webhook/{provider}", post(webhook)),
        ("/api/voice/webhook/{provider}/status", post(webhook_status)),
        ("/api/voice/calls", get(list_calls)),
        ("/api/voice/telephony/health", get(telephony_health)),
    ];
    // axum's own 2 MiB default would refuse base64 recordings Node takes.
    routes
        .into_iter()
        .map(|(path, r)| (path, r.layer(DefaultBodyLimit::max(NODE_BODY_LIMIT))))
        .collect()
}

/// Node (`@hono/node-server`) sets no body limit; its HTTP layer reads every
/// body as one string, so V8's `MAX_STRING_LENGTH` is the real ceiling,
/// inclusive (recorded in `tests/voice_body_limit_fixture.json`).
// ponytail: counted in bytes; Node counts UTF-16 units after decoding, so
// non-ASCII bodies slightly above this still pass Node. Base64 audio is ASCII.
pub(crate) const NODE_BODY_LIMIT: usize = 536_870_888;

// ── request schemas (Elysia `t`) ────────────────────────────────────────

fn invalid(what: &str) -> Failure {
    Failure::Validation(what.into())
}

/// The JSON object body, or 422.
fn object(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(invalid("body")),
    }
}

/// JavaScript `length`: UTF-16 code units.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `t.Optional(t.String({ minLength, maxLength }))`.
fn opt_str<'a>(
    m: &'a Map<String, Value>,
    k: &str,
    min: usize,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    match m.get(k) {
        None => Ok(None),
        Some(Value::String(s)) if (min..=max).contains(&js_len(s)) => Ok(Some(s)),
        Some(_) => Err(invalid(k)),
    }
}

fn req_str<'a>(
    m: &'a Map<String, Value>,
    k: &str,
    min: usize,
    max: usize,
) -> Result<&'a str, Failure> {
    opt_str(m, k, min, max)?.ok_or_else(|| invalid(k))
}

fn opt_bool(m: &Map<String, Value>, k: &str) -> Result<Option<bool>, Failure> {
    match m.get(k) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid(k)),
    }
}

/// `t.Optional(t.Number({ minimum, maximum }))`.
fn opt_num(m: &Map<String, Value>, k: &str, min: f64, max: f64) -> Result<Option<Value>, Failure> {
    match m.get(k) {
        None => Ok(None),
        Some(v @ Value::Number(n)) if n.as_f64().is_some_and(|n| (min..=max).contains(&n)) => {
            Ok(Some(v.clone()))
        }
        Some(_) => Err(invalid(k)),
    }
}

fn one_of<'a>(
    m: &'a Map<String, Value>,
    k: &str,
    allowed: &[&str],
) -> Result<Option<&'a str>, Failure> {
    match m.get(k) {
        None => Ok(None),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(Some(s)),
        Some(_) => Err(invalid(k)),
    }
}

fn param(name: &str, max: usize) -> Result<(), Failure> {
    if js_len(name) > max {
        Err(invalid("params"))
    } else {
        Ok(())
    }
}

/// `SPEECH_SETTINGS`: each key nullable, typed as voice.ts declares it.
fn speech_settings(v: &Value) -> Result<(), Failure> {
    let Value::Object(m) = v else {
        return Err(invalid("speech"));
    };
    let nullable =
        |k: &str, ok: &dyn Fn(&Value) -> bool| m.get(k).is_none_or(|v| v.is_null() || ok(v));
    let s200 = |v: &Value| v.as_str().is_some_and(|s| js_len(s) <= 200);
    let num = |lo: f64, hi: f64| {
        move |v: &Value| {
            v.as_f64()
                .is_some_and(|n| v.is_number() && (lo..=hi).contains(&n))
        }
    };
    let lit = |set: &'static [&'static str]| {
        move |v: &Value| v.as_str().is_some_and(|s| set.contains(&s))
    };
    let realtime = |v: &Value| {
        v.as_object().is_some_and(|r| {
            r.get("protocol")
                .and_then(Value::as_str)
                .is_some_and(|p| matches!(p, "openai" | "nemo" | "off"))
                && r.get("url")
                    .is_none_or(|u| u.as_str().is_some_and(|u| js_len(u) <= 2048))
                && r.get("sampleRate").is_none_or(num(8000.0, 48000.0))
        })
    };
    let ok = nullable("streamingModel", &s200)
        && nullable("voices", &|v| {
            v.as_array()
                .is_some_and(|a| a.len() <= 500 && a.iter().all(s200))
        })
        && nullable("formats", &|v| {
            v.as_array().is_some_and(|a| {
                a.len() <= 6
                    && a.iter()
                        .all(lit(&["mp3", "wav", "opus", "ogg", "pcm", "flac"]))
            })
        })
        && nullable("sampleRate", &num(8000.0, 96000.0))
        && nullable("voice", &s200)
        && nullable("instructions", &lit(&["field", "prefix", "none"]))
        && ["cloning", "streams", "speed"]
            .iter()
            .all(|k| nullable(k, &Value::is_boolean))
        && nullable("extraBody", &Value::is_object)
        && nullable("upload", &lit(&["any", "wav"]))
        && nullable("realtime", &realtime)
        && nullable("device", &lit(&["auto", "cpu", "cuda"]))
        && nullable("computeType", &|v| {
            v.as_str().is_some_and(|s| js_len(s) <= 40)
        });
    if ok { Ok(()) } else { Err(invalid("speech")) }
}

// ── shared helpers ──────────────────────────────────────────────────────

fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(status, body)| Reply::status(status, body))
}

fn user_id(p: &Principal) -> &str {
    p.user.as_ref().map_or("", |u| u.id.as_str())
}

fn error(status: StatusCode, msg: impl Into<String>) -> Reply {
    Reply::status(status, json!({ "error": msg.into() }))
}

fn error_response(status: StatusCode, msg: impl Into<String>) -> Response {
    error(status, msg).into_response()
}

fn reply_response(status: StatusCode, body: Value) -> Response {
    Reply::status(status, body).into_response()
}

/// `canActInSession(findById(id), user, 'voice')`: the caller's own,
/// non-room session. A non-uuid id finds nothing.
// ponytail: Node's lookup throws a database error for a non-uuid id
// (transcribe answers it 200 `{ error }`, speak 500); here it is not found.
async fn may_speak_in(db: &sqlx::PgPool, user: &str, session: &str) -> Result<bool, Failure> {
    if !is_uuid(session) {
        return Ok(false);
    }
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1::uuid AND kind <> 'room' AND user_id::text = $2)",
    )
    .bind(session)
    .bind(user)
    .fetch_one(db)
    .await?)
}

async fn allow_hosted(sp: &Speech<'_>, user: &str) -> Result<bool, Failure> {
    Ok(sp.registry.may_use_install_models(Some(user)).await?)
}

/// A response with raw bytes (`new Response(bytes, { headers })`).
fn bytes_response(
    content_type: &str,
    body: Vec<u8>,
    extra: &[(header::HeaderName, String)],
) -> Response {
    let mut res = (StatusCode::OK, body).into_response();
    if let Ok(v) = content_type.parse() {
        res.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    for (k, v) in extra {
        if let Ok(v) = v.parse() {
            res.headers_mut().insert(k.clone(), v);
        }
    }
    res
}

// ── speech ──────────────────────────────────────────────────────────────

/// `POST /api/voice/transcribe`.
pub(crate) async fn transcribe(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = object(&body)?;
    req_str(&b, "audio", 0, usize::MAX)?;
    opt_str(&b, "format", 0, usize::MAX)?;
    let model = opt_str(&b, "model", 0, usize::MAX)?;
    let session = opt_str(&b, "sessionId", 0, 100)?;
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    if model.is_some_and(|m| !m.is_empty() && m != "auto" && m != "local") && !user.is_admin {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "Only an admin may choose the transcription engine.",
        ));
    }
    let sp = Speech::new(&state)?;
    if let Some(s) = session.filter(|s| !s.is_empty())
        && !may_speak_in(sp.db, &user.id, s).await?
    {
        return Ok(error(StatusCode::NOT_FOUND, "Session not found"));
    }
    let hosted = allow_hosted(&sp, &user.id).await?;
    let audio = telephony::node_base64(b.get("audio").and_then(Value::as_str).unwrap_or_default())
        .unwrap_or_default();
    let req = engines::SpeechReq {
        user: Some(&user.id),
        session: session.filter(|s| !s.is_empty()),
        overriding: model.filter(|m| !m.is_empty()),
        allow_hosted: hosted,
    };
    let format = b
        .get("format")
        .and_then(Value::as_str)
        .filter(|f| !f.is_empty())
        .unwrap_or("webm");
    Ok(
        match sp
            .transcribe_with_lane(&audio, &req, Some(format), false)
            .await?
        {
            Ok(h) => Reply::ok(
                json!({ "text": h.text, "model": h.model, "language": h.language, "duration": h.duration }),
            ),
            Err(engines::LaneError::NotConfigured) => Reply::status(
                StatusCode::CONFLICT,
                json!({ "error": Dir::Stt.not_configured(), "code": "capability_not_configured", "capability": Dir::Stt.capability() }),
            ),
            Err(engines::LaneError::Failed(e)) => {
                tracing::error!(error = %e, "Voice transcription failed");
                Reply::ok(json!({ "error": e }))
            }
        },
    )
}

/// `POST /api/voice/speak`.
pub(crate) async fn speak(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Response, Failure> {
    let b = object(&body)?;
    let text = req_str(&b, "text", 1, 5000)?;
    for (k, max) in [
        ("voice", 200),
        ("voice_id", 200),
        ("profile", 60),
        ("instructions", 1000),
        ("model", 200),
        ("sessionId", 100),
    ] {
        opt_str(&b, k, 0, max)?;
    }
    opt_num(&b, "speed", 0.5, 2.0)?;
    let raw = opt_bool(&b, "raw")?;
    one_of(&b, "format", &["mp3", "wav", "pcm", "flac", "opus"])?;
    let Some(user) = p.user.as_ref() else {
        return Ok(error_response(
            StatusCode::UNAUTHORIZED,
            "Not authenticated",
        ));
    };
    let sp = Speech::new(&state)?;
    if let Some(s) = b
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        && !may_speak_in(sp.db, &user.id, s).await?
    {
        return Ok(error_response(StatusCode::NOT_FOUND, "Session not found"));
    }
    let said = if raw == Some(true) {
        text.to_owned()
    } else {
        speech_text::for_speech(text)
    };
    if said.is_empty() {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "Nothing to say: the text is only markup, code or sources.",
        ));
    }
    let model = b
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    if model.is_some() && !user.is_admin {
        return Ok(error_response(
            StatusCode::FORBIDDEN,
            "Only an admin may choose the speech engine.",
        ));
    }
    let hosted = allow_hosted(&sp, &user.id).await?;
    let str_field = |k: &str| b.get(k).and_then(Value::as_str);
    let req = engines::SpeechReq {
        user: Some(&user.id),
        session: str_field("sessionId").filter(|s| !s.is_empty()),
        overriding: model,
        allow_hosted: hosted,
    };
    let format = str_field("format");
    let speak = engines::SpeakReq {
        // `body.voice ?? body.voice_id`.
        voice: str_field("voice").or_else(|| str_field("voice_id")),
        profile: str_field("profile"),
        instructions: str_field("instructions"),
        speed: b.get("speed").and_then(Value::as_f64),
        format,
        strict_format: format.is_some_and(|f| !f.is_empty()),
    };
    Ok(match sp.synthesize_with_lane(&said, &req, &speak).await? {
        Ok(spoken) => bytes_response(
            &spoken.content_type,
            spoken.audio,
            &[(
                header::HeaderName::from_static("x-speech-model"),
                octipus_models::js::encode_uri_component(&spoken.model),
            )],
        ),
        Err(engines::LaneError::NotConfigured) => reply_response(
            StatusCode::CONFLICT,
            json!({ "error": Dir::Tts.not_configured(), "code": "capability_not_configured", "capability": Dir::Tts.capability() }),
        ),
        Err(engines::LaneError::Failed(e)) => {
            let status = if regex::Regex::new(
                r"writes .* only|may not use|No voice profile|not a text-to-speech engine",
            )
            .is_ok_and(|r| r.is_match(&e))
            {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            tracing::error!(error = %e, "Voice synthesis failed");
            error_response(status, e)
        }
    })
}

/// `GET /api/voice/voices`.
pub(crate) async fn voices(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(q): RawQuery,
) -> Result<Reply, Failure> {
    let query = super::notifications::query_map(q.as_deref());
    let model = query.get("model").map(String::as_str);
    if model.is_some_and(|m| js_len(m) > 200) {
        return Err(invalid("query"));
    }
    let Some(user) = p.user.as_ref() else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let sp = Speech::new(&state)?;
    let hosted = allow_hosted(&sp, &user.id).await?;
    let overriding = if user.is_admin {
        model.filter(|m| !m.is_empty())
    } else {
        None
    };
    let req = engines::SpeechReq {
        user: Some(&user.id),
        session: None,
        overriding,
        allow_hosted: hosted,
    };
    let mut out = match sp.speech_voices(&req).await? {
        Ok((model, voices)) => json!({ "model": model, "voices": voices }),
        Err(reason) => json!({ "model": null, "voices": [], "reason": reason }),
    };
    let c = ctx(&state).await?;
    out["active"] = profiles::active_name(&c).await?.into();
    out["profiles"] = profiles::list(&c)
        .await?
        .into_iter()
        .map(|mut pr| {
            let has_clip = pr.get("refAudio").is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()));
            pr.remove("refAudio");
            pr.remove("refAudioType");
            if user.is_admin {
                pr.insert("hasClip".into(), has_clip.into());
                Value::Object(pr)
            } else {
                json!({ "name": pr.get("name"), "description": pr.get("description"), "voice": pr.get("voice"), "hasClip": has_clip })
            }
        })
        .collect();
    Ok(Reply::ok(out))
}

/// The profile as the routes answer it: no clip file, `hasClip`.
fn shown(mut profile: profiles::Profile) -> Value {
    let has_clip = profile
        .remove("refAudio")
        .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()));
    profile.remove("refAudioType");
    profile.insert("hasClip".into(), has_clip.into());
    Value::Object(profile)
}

/// `PUT /api/voice/profiles/{name}`.
pub(crate) async fn put_profile(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    param(&name, 60)?;
    let b = object(&body)?;
    for (k, max) in [
        ("description", 300),
        ("voice", 200),
        ("instructions", 1000),
        ("refText", 2000),
        ("model", 200),
    ] {
        opt_str(&b, k, 0, max)?;
    }
    opt_num(&b, "speed", 0.5, 2.0)?;
    let active = opt_bool(&b, "active")?;
    let clip = match b.get("clip") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::Object(c)) => {
            let data = req_str(c, "data", 0, 14_000_000)?;
            let mime = req_str(c, "mimeType", 0, 100)?;
            // `Buffer.from(data, 'base64')`: lenient, never throws.
            let bytes = telephony_b64(data);
            Some(Some((bytes, mime.to_owned())))
        }
        Some(_) => return Err(invalid("clip")),
    };
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let user = user_id(&p);
    let c = ctx(&state).await?;
    let field = |k: &str| b.get(k).and_then(Value::as_str).map(str::to_owned);
    let input = profiles::Input {
        name,
        description: field("description"),
        voice: field("voice"),
        instructions: field("instructions"),
        ref_text: field("refText"),
        speed: b.get("speed").cloned(),
        model: field("model"),
        clip,
    };
    let profile = match profiles::save(&c, input, user).await? {
        Ok(pr) => pr,
        Err(e) => return Ok(error(StatusCode::BAD_REQUEST, e)),
    };
    if active == Some(true) {
        let saved = profile
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // A fresh snapshot: `c` was taken before the save.
        let c = ctx(&state).await?;
        if let Err(e) = profiles::set_active(&c, &saved, user).await? {
            return Ok(error(StatusCode::BAD_REQUEST, e));
        }
    }
    Ok(Reply::ok(json!({ "profile": shown(profile) })))
}

fn telephony_b64(s: &str) -> Vec<u8> {
    use base64::Engine as _;
    let clean: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_'))
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    let keep = if clean.len() % 4 == 1 {
        &clean[..clean.len() - 1]
    } else {
        &clean[..]
    };
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(keep)
        .unwrap_or_default()
}

/// `DELETE /api/voice/profiles/{name}`.
pub(crate) async fn delete_profile(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    param(&name, 60)?;
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let c = ctx(&state).await?;
    if !profiles::delete(&c, &name, user_id(&p)).await? {
        return Ok(error(StatusCode::NOT_FOUND, "No such voice profile"));
    }
    Ok(Reply::ok(json!({ "ok": true })))
}

/// `POST /api/voice/profiles/active`.
pub(crate) async fn set_active_profile(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = object(&body)?;
    let name = req_str(&b, "name", 0, 60)?.to_owned();
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let c: Ctx<'_> = ctx(&state).await?;
    match profiles::set_active(&c, &name, user_id(&p)).await? {
        Ok(()) => Ok(Reply::ok(json!({ "active": name }))),
        Err(e) => Ok(error(StatusCode::NOT_FOUND, e)),
    }
}

/// `GET /api/voice/profiles/{name}/clip`.
pub(crate) async fn profile_clip(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Response, Failure> {
    param(&name, 60)?;
    if let Some(r) = denied(&p) {
        return Ok(r.into_response());
    }
    let c = ctx(&state).await?;
    let clip = match profiles::get(&c, &name).await? {
        Some(pr) => profiles::clip(&pr).await?,
        None => None,
    };
    Ok(match clip {
        Some((data, mime)) => bytes_response(&mime, data, &[]),
        None => error(StatusCode::NOT_FOUND, "No reference clip").into_response(),
    })
}

/// `GET /api/voice/status`.
pub(crate) async fn status(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let sp = Speech::new(&state)?;
    let hosted = allow_hosted(&sp, &user.id).await?;
    let stt = sp.status(Dir::Stt, hosted).await?;
    let tts = sp.status(Dir::Tts, hosted).await?;
    let on = |v: &Value| v["available"].as_bool().unwrap_or(false);
    let local = stt["local"].as_bool().unwrap_or(false);
    let mut out = json!({
        "mobileVoice": true,
        "sttAvailable": on(&stt),
        "sttReason": stt["reason"],
        "sttLocal": on(&stt) && local,
        "sttExternal": on(&stt) && !local,
        "ttsAvailable": on(&tts),
        "ttsReason": tts["reason"],
        "sttEnabled": on(&stt),
        "ttsEnabled": on(&tts),
        "localWhisper": stt["engine"] == "whisper",
    });
    if user.is_admin {
        out["sttModel"] = stt["model"].clone();
        out["sttEngine"] = stt["engine"].clone();
        out["ttsModel"] = tts["model"].clone();
        out["ttsEngine"] = tts["engine"].clone();
        out["ttsProvider"] = tts["engine"].clone();
    }
    // `config.voice.language`: the setting, else `en`.
    let c = ctx(&state).await?;
    let language = c.get("voice.language").await?;
    out["language"] = language
        .as_str()
        .filter(|l| !l.is_empty())
        .unwrap_or("en")
        .into();
    Ok(Reply::ok(out))
}

/// `GET /api/voice/engines`.
pub(crate) async fn engines(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let sp = Speech::new(&state)?;
    let hosted = allow_hosted(&sp, user_id(&p)).await?;
    Ok(Reply::ok(sp.overview(hosted).await?))
}

/// `POST /api/voice/engines/use`.
pub(crate) async fn use_engine(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = object(&body)?;
    let dir = one_of(&b, "direction", &["stt", "tts"])?
        .and_then(Dir::parse)
        .ok_or_else(|| invalid("direction"))?;
    let kind = one_of(
        &b,
        "engine",
        &[
            "whisper",
            "fasterwhisper",
            "kokoro",
            "piper",
            "mistral",
            "openai",
        ],
    )?
    .and_then(Kind::parse)
    .ok_or_else(|| invalid("engine"))?;
    let size = opt_str(&b, "size", 0, 120)?;
    let model_path = opt_str(&b, "modelPath", 0, 4096)?;
    let make_primary = opt_bool(&b, "makePrimary")?.unwrap_or(false);
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let sp = Speech::new(&state)?;
    Ok(
        match sp
            .use_engine(kind, dir, size, model_path, make_primary)
            .await?
        {
            Ok(v) => Reply::ok(v),
            Err(e) => error(StatusCode::BAD_REQUEST, e),
        },
    )
}

/// `POST /api/voice/engines/server`.
pub(crate) async fn use_server(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = object(&body)?;
    one_of(&b, "direction", &["stt", "tts"])?.ok_or_else(|| invalid("direction"))?;
    req_str(&b, "endpoint", 0, 2048)?;
    req_str(&b, "modelId", 1, 200)?;
    opt_str(&b, "name", 0, 120)?;
    opt_str(&b, "apiKeyRef", 0, 200)?;
    if let Some(s) = b.get("speech") {
        speech_settings(s)?;
    }
    opt_bool(&b, "makePrimary")?;
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let sp = Speech::new(&state)?;
    Ok(match sp.use_server(&b).await? {
        Ok(v) => Reply::ok(v),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    })
}

/// The install speech row `name`, or `None` (404 `No such speech engine`).
async fn speech_row(
    sp: &Speech<'_>,
    name: &str,
) -> Result<Option<octipus_models::registry::ModelConfigRow>, Failure> {
    Ok(sp
        .registry
        .get_model(name)
        .await?
        .filter(|r| r.owner_user_id.is_none() && speech::direction(r).is_some()))
}

/// `PATCH /api/voice/engines/{name}`.
pub(crate) async fn patch_engine(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    param(&name, 200)?;
    let b = object(&body)?;
    if let Some(s) = b.get("speech") {
        speech_settings(s)?;
    }
    let model_path = opt_str(&b, "modelPath", 0, 4096)?;
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let sp = Speech::new(&state)?;
    let Some(row) = speech_row(&sp, &name).await? else {
        return Ok(error(StatusCode::NOT_FOUND, "No such speech engine"));
    };
    let stored = row
        .metadata
        .get("speech")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let patch = b
        .get("speech")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let merged = speech::merge_speech(&stored, &patch);
    if let Some(problem) = speech::realtime_url_problem(&merged, Some(&speech::data_policy(&row))) {
        return Ok(error(StatusCode::BAD_REQUEST, problem));
    }
    let mut metadata = row.metadata.as_object().cloned().unwrap_or_default();
    metadata.insert("speech".into(), Value::Object(merged));
    if let Some(mp) = model_path {
        if mp.is_empty() {
            metadata.remove("modelPath");
        } else {
            metadata.insert("modelPath".into(), mp.into());
        }
    }
    sp.set_metadata(&row, &Value::Object(metadata)).await?;
    Ok(Reply::ok(json!({ "ok": true })))
}

/// `DELETE /api/voice/engines/{name}`.
pub(crate) async fn delete_engine(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(name): Path<String>,
) -> Result<Reply, Failure> {
    param(&name, 200)?;
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let sp = Speech::new(&state)?;
    let Some(row) = speech_row(&sp, &name).await? else {
        return Ok(error(StatusCode::NOT_FOUND, "No such speech engine"));
    };
    sp.delete(&row).await?;
    Ok(Reply::ok(json!({ "ok": true })))
}

/// `POST /api/voice/engines/install`.
pub(crate) async fn install_engine(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = object(&body)?;
    let engine = one_of(&b, "engine", &["whisper", "fasterwhisper", "kokoro"])?
        .ok_or_else(|| invalid("engine"))?;
    opt_str(&b, "size", 0, 120)?;
    opt_bool(&b, "makePrimary")?;
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let engine = match engine {
        "whisper" => "whisper",
        "fasterwhisper" => "fasterwhisper",
        _ => "kokoro",
    };
    let size = b.get("size").and_then(Value::as_str);
    let make_primary = b
        .get("makePrimary")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Reply::ok(
        json!({ "job": install::start(&state, engine, size, make_primary) }),
    ))
}

/// `GET /api/voice/calls`.
pub(crate) async fn list_calls(Extension(p): Extension<Principal>) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    Ok(Reply::ok(json!({ "calls": telephony::list_calls() })))
}

// ── telephony ───────────────────────────────────────────────────────────

/// `getTelephonyProvider(name)`: the configured carrier with its
/// credentials (system vault first, then the first real admin's).
async fn telephony_provider(
    state: &AppState,
    c: &Ctx<'_>,
    name: Option<&str>,
) -> Result<Option<telephony::Provider>, Failure> {
    let configured = c.get("voice.telephonyProvider").await?;
    let name = match name {
        Some(n) if !n.is_empty() => n.to_owned(),
        _ => configured.as_str().unwrap_or_default().to_owned(),
    };
    if name.is_empty() || name == "disabled" {
        return Ok(None);
    }
    let db = state.db()?;
    let Some(native) = state.native.as_ref() else {
        return Ok(None);
    };
    let keys = native.vault_keys().await?;
    let admin: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM users WHERE is_admin AND username NOT LIKE 'e2e\\_test\\_%' LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .unwrap_or_else(|err| {
        tracing::warn!(%err, "Telephony credential lookup in the admin vault failed");
        None
    });
    let secret = async |key: &str| -> Result<Option<String>, Failure> {
        if let Some(v) = super::vault::get_by_name(db, &keys, "system", key)
            .await?
            .filter(|v| !v.is_empty())
        {
            return Ok(Some(v));
        }
        // Node reads the admin's vault inside its try/catch: a row no key
        // decrypts is a warning and "no credential", not a 500.
        if let Some(a) = &admin {
            match super::vault::get_by_name(db, &keys, a, key).await {
                Ok(v) => return Ok(v.filter(|v| !v.is_empty())),
                Err(err) => tracing::warn!(
                    err = ?err,
                    key,
                    "Telephony credential lookup in the admin vault failed"
                ),
            }
        }
        Ok(None)
    };
    // `voice.phoneNumber` first, the carrier's vault entry after.
    let phone = c.get("voice.phoneNumber").await?;
    let from = async |carrier: &str| -> Result<String, Failure> {
        Ok(match phone.as_str().filter(|n| !n.is_empty()) {
            Some(n) => n.to_owned(),
            None => secret(&format!("{carrier}_phone_number"))
                .await?
                .unwrap_or_default(),
        })
    };
    Ok(match name.as_str() {
        "twilio" => match (
            secret("twilio_account_sid").await?,
            secret("twilio_auth_token").await?,
        ) {
            (Some(account_sid), Some(auth_token)) => Some(telephony::Provider::Twilio {
                account_sid,
                auth_token,
                from: from("twilio").await?,
            }),
            _ => None,
        },
        "telnyx" => {
            let api_key = secret("telnyx_api_key").await?;
            let public_key = secret("telnyx_public_key").await?;
            let connection_id = secret("telnyx_connection_id").await?.unwrap_or_default();
            match api_key {
                Some(api_key) => Some(telephony::Provider::Telnyx {
                    api_key,
                    public_key,
                    from: from("telnyx").await?,
                    connection_id,
                }),
                None => None,
            }
        }
        "plivo" => match (
            secret("plivo_auth_id").await?,
            secret("plivo_auth_token").await?,
        ) {
            (Some(auth_id), Some(auth_token)) => Some(telephony::Provider::Plivo {
                auth_id,
                auth_token,
                from: from("plivo").await?,
            }),
            _ => None,
        },
        _ => None,
    })
}

/// `getTelephonyProvider()` for the `voice` tool group.
pub(crate) async fn tool_provider(state: &AppState) -> Result<Option<telephony::Provider>, String> {
    let c = ctx(state).await.map_err(|e| format!("{e:?}"))?;
    telephony_provider(state, &c, None)
        .await
        .map_err(|e| format!("{e:?}"))
}

/// `resetTelephonyProvider()` after a telephony secret changed: Rust keeps
/// no provider cache, so what is left is the `voice` capability re-probe
/// (`getCapabilityService().reprobe('voice')`), in the background as in Node.
pub(crate) fn reset_telephony(state: Arc<AppState>) {
    tokio::spawn(async move {
        if let Err(err) = reprobe_voice(&state).await {
            tracing::error!(%err, "voice capability re-probe failed after telephony reset");
        }
    });
}

/// `reprobe('voice')`: the voice tool's `checkAvailability`, upserted.
async fn reprobe_voice(state: &AppState) -> Result<(), Failure> {
    let c = ctx(state).await?;
    let (available, degraded, reason) = match telephony_provider(state, &c, None).await {
        Ok(None) => (
            false,
            false,
            Some("No telephony provider configured (voice.telephonyProvider)".to_owned()),
        ),
        Ok(Some(provider)) => {
            let health = provider.health().await;
            if health.get("healthy").and_then(Value::as_bool) == Some(true) {
                (true, false, None)
            } else {
                (
                    false,
                    true,
                    health
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                )
            }
        }
        Err(err) => (
            false,
            false,
            Some(format!("Telephony is not available: {err}")),
        ),
    };
    sqlx::query(
        "INSERT INTO capabilities (tool_id, available, degraded, reason, version, path, installer_kind, checked_at)
         VALUES ('voice', $1, $2, $3, NULL, NULL, 'manual', date_trunc('milliseconds', clock_timestamp()))
         ON CONFLICT (tool_id) DO UPDATE SET available = $1, degraded = $2, reason = $3, version = NULL,
           path = NULL, checked_at = date_trunc('milliseconds', clock_timestamp()),
           updated_at = date_trunc('milliseconds', clock_timestamp())",
    )
    .bind(available)
    .bind(degraded)
    .bind(reason)
    .execute(state.db()?)
    .await?;
    tracing::info!(tool_id = "voice", available, "capability re-probed");
    Ok(())
}

/// `GET /api/voice/telephony/health`.
pub(crate) async fn telephony_health(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    Ok(Reply::ok(telephony_status(&state).await?))
}

/// The body of [`telephony_health`] without the caller check (the boot
/// capability probe).
pub(crate) async fn telephony_status(state: &Arc<AppState>) -> Result<Value, Failure> {
    let c = ctx(state).await?;
    let Some(provider) = telephony_provider(state, &c, None).await? else {
        return Ok(json!({ "configured": false, "provider": null }));
    };
    let mut out = json!({ "configured": true, "provider": provider.name() });
    if let Value::Object(h) = provider.health().await {
        for (k, v) in h {
            out[k] = v;
        }
    }
    Ok(out)
}

/// `GET /api/voice/webhook/audio/{id}`: a spoken line the carrier fetches.
pub(crate) async fn webhook_audio(Path(id): Path<String>) -> Result<Response, Failure> {
    param(&id, 64)?;
    Ok(match reply::call_audio(&id) {
        Some((audio, content_type)) => {
            let len = audio.len().to_string();
            bytes_response(
                &content_type,
                audio,
                &[
                    (header::CONTENT_LENGTH, len),
                    (header::CACHE_CONTROL, "no-store".into()),
                ],
            )
        }
        None => error_response(StatusCode::NOT_FOUND, "Not found"),
    })
}

/// The webhook's fields: a form (Twilio, Plivo) or JSON (Telnyx).
fn webhook_fields(raw: &str, content_type: &str) -> Map<String, Value> {
    if content_type.contains("x-www-form-urlencoded") {
        let mut m = Map::new();
        for (k, v) in url::form_urlencoded::parse(raw.as_bytes()).into_owned() {
            m.insert(k, v.into());
        }
        return m;
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(m)) => m,
        Ok(_) => Map::new(),
        Err(err) => {
            tracing::warn!(%err, content_type, "Voice webhook body is neither a form nor JSON");
            Map::new()
        }
    }
}

/// `signedWebhookUrl(publicBase, request.url)`.
fn signed_url(public_base: &str, headers: &HeaderMap, path_and_query: &str) -> String {
    if public_base.is_empty() {
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("localhost");
        return format!("http://{host}{path_and_query}");
    }
    format!("{}{path_and_query}", public_base.trim_end_matches('/'))
}

/// `handleVoiceWebhook(provider, raw, request)`: `None` = signature refused.
async fn handle_webhook(
    state: &Arc<AppState>,
    provider: &str,
    req: Request,
) -> Result<Option<telephony::Reply>, Failure> {
    let (parts, body) = req.into_parts();
    let raw = axum::body::to_bytes(body, NODE_BODY_LIMIT)
        .await
        .map_err(|_| invalid("body"))?;
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let mut headers: HashMap<String, String> = HashMap::new();
    for (k, v) in &parts.headers {
        let v = String::from_utf8_lossy(v.as_bytes()).into_owned();
        headers
            .entry(k.as_str().to_owned())
            .and_modify(|e| {
                e.push_str(", ");
                e.push_str(&v);
            })
            .or_insert(v);
    }
    let c = ctx(state).await?;
    let public_base = c
        .get("voice.publicUrl")
        .await?
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let pq = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path().to_owned(), |p| p.as_str().to_owned());
    let url = signed_url(&public_base, &parts.headers, &pq);
    let Some(carrier) = telephony_provider(state, &c, Some(provider)).await? else {
        return Ok(Some(telephony::Reply {
            content_type: "application/xml",
            body: "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Hangup/></Response>".into(),
        }));
    };
    if !carrier.verify(&headers, &raw, &url, chrono::Utc::now().timestamp_millis()) {
        tracing::warn!(
            provider,
            "Voice webhook refused: signature verification failed"
        );
        return Ok(None);
    }
    let fields = webhook_fields(&raw, headers.get("content-type").map_or("", String::as_str));
    let event = carrier.parse(&fields);
    let get = async |k: &str| c.get(k).await;
    let language = get("voice.language").await?.as_str().map(str::to_owned);
    let call_assistant = telephony::call_assistant_entries(&get("voice.callAssistant").await?);
    let assistant_user = match telephony::listed_caller(&event, &call_assistant) {
        Some(username) => {
            let found: Option<(String, bool)> =
                sqlx::query_as("SELECT id::text, is_active FROM users WHERE username = $1 LIMIT 1")
                    .bind(&username)
                    .fetch_optional(state.db()?)
                    .await?;
            let id = found.filter(|(_, active)| *active).map(|(id, _)| id);
            if id.is_none() {
                tracing::warn!(user = %username, "voice.callAssistant names a user that does not exist: restricted phone reply");
            }
            id
        }
        None => None,
    };
    let streaming = get("voice.streaming").await?;
    let host = reply::Host {
        state,
        audio_base: reply::audio_base(&public_base, &url),
    };
    let flow = telephony::Flow {
        host: Some(&host),
        provider: &carrier,
        callback_url: url,
        public_base,
        settings: telephony::FlowSettings {
            language,
            inbound_policy: get("voice.inboundPolicy")
                .await?
                .as_str()
                .map(str::to_owned),
            inbound_allow_from: get("voice.inboundAllowFrom")
                .await?
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            streaming: streaming == Value::Bool(true) || streaming == "true",
        },
        assistant_user,
    };
    flow.handle(&event)
        .await
        .map(Some)
        .map_err(Failure::Internal)
}

fn refused() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "Webhook signature verification failed",
    )
    .into_response()
}

/// `POST /api/voice/webhook/{provider}`.
pub(crate) async fn webhook(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
    req: Request,
) -> Result<Response, Failure> {
    Ok(match handle_webhook(&state, &provider, req).await? {
        None => refused(),
        Some(r) => bytes_response(r.content_type, r.body.into_bytes(), &[]),
    })
}

/// `POST /api/voice/webhook/{provider}/status`.
pub(crate) async fn webhook_status(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
    req: Request,
) -> Result<Response, Failure> {
    Ok(match handle_webhook(&state, &provider, req).await? {
        None => refused(),
        Some(_) => Reply::ok(json!({ "ok": true })).into_response(),
    })
}

// ── sockets ─────────────────────────────────────────────────────────────

fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    serde_urlencoded::from_str::<Vec<(String, String)>>(query.unwrap_or_default())
        .ok()?
        .into_iter()
        .find_map(|(k, v)| (k == name).then_some(v))
}

/// Send `frames`, then close with `code`/`reason` (Node's `ws.send` then `ws.close`).
async fn answer_and_close(mut socket: WebSocket, frames: Vec<Value>, code: u16, reason: String) {
    for f in frames {
        if socket
            .send(Message::Text(f.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
    let reason = String::from_utf16_lossy(&reason.encode_utf16().take(100).collect::<Vec<_>>());
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
    // Let the peer's close reply arrive before the socket is dropped.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        use futures_util::StreamExt;
        while let Some(Ok(m)) = socket.next().await {
            if matches!(m, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

/// Admit upgrades on the application host when the voice module is active.
async fn upgrade(
    state: &AppState,
    req: Request,
) -> Option<(WebSocketUpgrade, axum::http::request::Parts)> {
    let native = state.native.as_ref()?;
    let settings = tokio::time::timeout(
        crate::routes::health::PROBE_TIMEOUT,
        native.settings().current(),
    )
    .await
    .ok()
    .flatten()?;
    if crate::pipeline::guards::module_off(req.uri().path(), &settings.modules_enabled).is_some()
        || crate::pipeline::on_artifact_host(native.settings().env(), &settings, &req)
    {
        return None;
    }
    let (mut parts, _) = req.into_parts();
    let up = WebSocketUpgrade::from_request_parts(&mut parts, &())
        .await
        .ok()?;
    Some((up, parts))
}

fn missing_upgrade() -> Response {
    crate::pipeline::json_response(StatusCode::NOT_FOUND, &json!({"error":"Not found"}))
}

/// A refused `/voice` socket: the frames to send, then the close.
type Refusal = (Vec<Value>, u16, String);

/// What a `/voice` socket let in runs.
enum Admitted {
    Dictation(Box<Dictation>),
    Conversation(Talk),
}

/// A conversation socket let in (`openConversation` up to its settings).
struct Talk {
    user: String,
    mark: u64,
    session: String,
    /// The chat exists already (else the first utterance creates it).
    exists: bool,
    hosted: bool,
    /// An admin's `?engine=` / `?tts=`.
    stt: Option<String>,
    tts: Option<String>,
}

/// A dictation socket let in: the Transcription row that listens and whose.
struct Dictation {
    row: octipus_models::registry::ModelConfigRow,
    user: String,
    /// `userChangeMark()` taken before the token was checked.
    mark: u64,
}

/// What `/voice` answers before any audio: a dictation to run, or the
/// refusal frames and close.
async fn voice_admission(state: &Arc<AppState>, query: Option<&str>) -> Result<Admitted, Refusal> {
    let Some(token) = query_param(query, "token").filter(|t| !t.is_empty()) else {
        return Err((vec![], 4001, "Authentication required".into()));
    };
    let mark = state.gateway().map_or(0, |g| g.user_changes().mark());
    let user = match PgBackend::new(state).validate_session(&token).await {
        Ok(Some(u)) => u,
        Ok(None) => return Err((vec![], 4001, "Invalid or expired token".into())),
        Err(err) => {
            tracing::error!(%err, "voice-ws: session check failed");
            return Err((vec![], 1011, "Internal error".into()));
        }
    };
    let refuse = |message: String, code: u16| {
        let reason = message.clone();
        (
            vec![json!({ "type": "error", "message": message })],
            code,
            reason,
        )
    };
    let res = async {
        let sp = Speech::new(state)?;
        let hosted = allow_hosted(&sp, &user.id).await?;
        let overriding = |name: &str| {
            query_param(query, name)
                .filter(|_| user.is_admin)
                .filter(|v| !v.is_empty())
        };
        let conversation = query_param(query, "mode").as_deref() == Some("conversation");
        let session = query_param(query, "session");
        let engine = overriding("engine");
        if conversation {
            let id = session.unwrap_or_default();
            if !is_uuid(&id) {
                return Ok(Err(refuse(
                    "A conversation needs the chat session it belongs to (?session=).".into(),
                    4002,
                )));
            }
            // A session that does not exist yet is a fresh chat: allowed.
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1::uuid)")
                    .bind(&id)
                    .fetch_one(sp.db)
                    .await?;
            if exists && !may_speak_in(sp.db, &user.id, &id).await? {
                return Ok(Err(refuse("Session not found".into(), 4002)));
            }
            return Ok(Ok(Admitted::Conversation(Talk {
                user: user.id.clone(),
                mark,
                session: id,
                exists,
                hosted,
                stt: engine,
                tts: overriding("tts"),
            })));
        }
        let session = session.filter(|s| !s.is_empty());
        if let Some(s) = session.as_deref()
            && !may_speak_in(sp.db, &user.id, s).await?
        {
            let (frames, _, _) = refuse("Session not found".into(), 4002);
            return Ok(Err((frames, 4002, "No STT engine".into())));
        }
        let req = engines::SpeechReq {
            user: Some(&user.id),
            session: session.as_deref(),
            overriding: engine.as_deref(),
            allow_hosted: hosted,
        };
        Ok(match sp.pick_for(Dir::Stt, &req).await? {
            Ok(row) => Ok(Admitted::Dictation(Box::new(Dictation {
                row,
                user: user.id.clone(),
                mark,
            }))),
            Err((e, _)) => {
                let (frames, _, _) = refuse(e, 4002);
                Err((frames, 4002, "No STT engine".into()))
            }
        })
    };
    match res.await {
        Ok(admitted) => admitted,
        Err::<_, Failure>(err) => {
            tracing::error!(%err, "voice-ws: admission failed");
            Err(refuse(err.to_string(), 4002))
        }
    }
}

/// `/voice` socket ids in the per-user socket tracker it shares with
/// browser-bridge. ponytail: a range of its own instead of sharing ws.rs's
/// counter; the two meet only after 2^62 browser-bridge sockets.
static VOICE_SOCKETS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 62);

/// 16 kHz mono s16le bytes per second.
const PCM_BYTES_PER_SECOND: usize = 32_000;

/// voice-ws.ts `appendTranscript` for a windowed engine: whole windows,
/// trimmed and space-joined.
fn append_transcript(full: &str, piece: &str) -> String {
    let t = piece.trim();
    if t.is_empty() {
        full.to_owned()
    } else if full.is_empty() {
        t.to_owned()
    } else {
        format!("{full} {t}")
    }
}

/// The dictation of voice-ws.ts: PCM in, the running transcript out, a
/// final transcript when the client says `stop`, then close 1000.
#[allow(clippy::too_many_lines)] // reader, transcriber and close in one place, as voice-ws.ts
async fn dictate(state: Arc<AppState>, socket: WebSocket, d: Dictation) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    // A slow engine more than 10 s behind sheds frames (Node's
    // ByteLengthQueuingStrategy high-water mark).
    const MAX_BUFFERED: usize = PCM_BYTES_PER_SECOND * 10;
    // `streamWindowSeconds` unset: two-second windows.
    const WINDOW: usize = PCM_BYTES_PER_SECOND * 2;
    let (mut tx, mut rx) = socket.split();
    // user-sockets.ts `trackUserSocket`: a deactivation closes this socket
    // (`closeUserSockets`); a change since `mark` closes it now.
    let socket_id = VOICE_SOCKETS.fetch_add(1, Ordering::Relaxed);
    let (revoke_tx, mut revoke) = tokio::sync::mpsc::unbounded_channel();
    let unmarked = UserChanges::default();
    let changes = state
        .gateway()
        .map_or(&unmarked, |g| g.user_changes().as_ref());
    if !state
        .browser_bridge()
        .track_unless_changed(socket_id, &d.user, revoke_tx, changes, d.mark)
    {
        let _ = tx
            .send(Message::Close(Some(CloseFrame {
                code: USER_CHANGED_CLOSE_CODE,
                reason: "Account changed".into(),
            })))
            .await;
        return;
    }
    let kind = speech::engine_kind(&d.row).map_or("", Kind::as_str);
    let send = |v: Value| Message::Text(v.to_string().into());
    if tx
        .send(send(json!({ "type": "ready", "engine": kind })))
        .await
        .is_err()
    {
        state.browser_bridge().untrack(socket_id);
        return;
    }
    let buffered = Arc::new(AtomicUsize::new(0));
    let heard = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let (chunks, mut pcm) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let reader = {
        let (buffered, heard, closed) = (buffered.clone(), heard.clone(), closed.clone());
        tokio::spawn(async move {
            while let Some(msg) = rx.next().await {
                match msg {
                    Ok(Message::Binary(b)) => {
                        if buffered.load(Ordering::SeqCst) >= MAX_BUFFERED {
                            continue; // shed load
                        }
                        buffered.fetch_add(b.len(), Ordering::SeqCst);
                        heard.fetch_add(b.len(), Ordering::SeqCst);
                        let _ = chunks.send(b.to_vec());
                    }
                    Ok(Message::Text(t)) => {
                        let stop =
                            serde_json::from_str::<Value>(&t).is_ok_and(|c| c["type"] == "stop");
                        if stop {
                            break; // the stream ends: the tail is flushed
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => {
                        closed.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => {}
                }
            }
            // The stream ends here (the transcriber flushes the tail); keep
            // reading after `stop` so a close is still noticed.
            drop(chunks);
            while let Some(msg) = rx.next().await {
                if matches!(msg, Ok(Message::Close(_)) | Err(_)) {
                    break;
                }
            }
            closed.store(true, Ordering::SeqCst);
        })
    };
    let mut outcome = Box::pin(async {
        let sp = Speech::new(&state).map_err(|e| e.to_string())?;
        let mut full = String::new();
        // A live engine hears as it goes: its pieces are joined verbatim
        // (a whitespace-only delta is the space between two words).
        if let Some(proto) = sp.live_protocol(&d.row, None).await? {
            let (up, up_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut up = Some(up);
            let mut pieces = live::open(proto, up_rx);
            loop {
                tokio::select! {
                    chunk = pcm.recv(), if up.is_some() => match chunk {
                        Some(c) => {
                            buffered.fetch_sub(c.len(), Ordering::SeqCst);
                            if let Some(u) = &up {
                                let _ = u.send(live::Input::Audio(c));
                            }
                        }
                        None => up = None,
                    },
                    piece = pieces.recv() => match piece {
                        Some(Ok(p)) => {
                            if closed.load(Ordering::SeqCst) {
                                return Ok(full);
                            }
                            match p {
                                live::Text::Delta(delta) => full.push_str(&delta),
                                live::Text::Final(text) => full = text,
                            }
                            let _ = tx
                                .send(send(json!({ "type": "transcript", "text": full, "final": false })))
                                .await;
                        }
                        Some(Err(e)) => return Err(e),
                        None => return Ok(full),
                    },
                }
            }
        }
        let mut acc: Vec<u8> = Vec::new();
        let mut ended = false;
        while !ended {
            match pcm.recv().await {
                Some(chunk) => {
                    buffered.fetch_sub(chunk.len(), Ordering::SeqCst);
                    acc.extend_from_slice(&chunk);
                }
                None => ended = true,
            }
            let mut windows: Vec<Vec<u8>> = Vec::new();
            while acc.len() >= WINDOW {
                windows.push(acc.drain(..WINDOW).collect());
            }
            if ended && !acc.is_empty() {
                windows.push(std::mem::take(&mut acc));
            }
            for w in windows {
                let text = sp.transcribe_window(&d.row, &w).await?;
                if text.is_empty() {
                    continue;
                }
                if closed.load(Ordering::SeqCst) {
                    return Ok(full);
                }
                full = append_transcript(&full, &text);
                let _ = tx
                    .send(send(
                        json!({ "type": "transcript", "text": full, "final": false }),
                    ))
                    .await;
            }
        }
        Ok::<_, String>(full)
    });
    let ended = tokio::select! {
        o = &mut outcome => Ok(o),
        Some(Outbound::Close(code, reason)) = revoke.recv() => Err((code, reason)),
    };
    drop(outcome);
    state.browser_bridge().untrack(socket_id);
    match ended {
        Err((code, reason)) => {
            // Revoked mid-dictation: nothing more reaches the account.
            closed.store(true, Ordering::SeqCst);
            let _ = tx
                .send(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })))
                .await;
        }
        Ok(Ok(full)) => {
            let _ = tx
                .send(send(
                    json!({ "type": "transcript", "text": full, "final": true }),
                ))
                .await;
        }
        Ok(Err(message)) => {
            tracing::error!(error = %message, engine = kind, "voice-ws stream transcription failed");
            let _ = tx
                .send(send(json!({ "type": "error", "message": message })))
                .await;
        }
    }
    // Counted against the bound row by what was heard.
    if let Ok(sp) = Speech::new(&state) {
        let mut units = Map::new();
        // `Math.round(bytes / 32000)`.
        let seconds =
            (heard.load(Ordering::SeqCst) + PCM_BYTES_PER_SECOND / 2) / PCM_BYTES_PER_SECOND;
        units.insert("seconds".into(), seconds.into());
        let req = engines::SpeechReq {
            user: Some(&d.user),
            ..engines::SpeechReq::default()
        };
        sp.record_usage(&d.row, true, &req, units, false).await;
    }
    if !closed.load(Ordering::SeqCst) {
        let _ = tx
            .send(Message::Close(Some(CloseFrame {
                code: 1000,
                reason: "done".into(),
            })))
            .await;
    }
    // Wait for the client's close reply; after a second stop reading, so a
    // peer that never closes does not keep the socket half alive.
    let mut reader = reader;
    if tokio::time::timeout(std::time::Duration::from_secs(1), &mut reader)
        .await
        .is_err()
    {
        reader.abort();
    }
}

/// `GET /voice`.
pub(crate) async fn voice_socket(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let Some((up, parts)) = upgrade(&state, req).await else {
        return missing_upgrade();
    };
    let query = parts.uri.query().map(str::to_owned);
    let mut res = up.on_upgrade(move |socket| async move {
        match voice_admission(&state, query.as_deref()).await {
            Ok(Admitted::Dictation(d)) => dictate(state, socket, *d).await,
            Ok(Admitted::Conversation(t)) => {
                talk::converse(state, socket, t, query.as_deref()).await;
            }
            Err((frames, code, reason)) => answer_and_close(socket, frames, code, reason).await,
        }
    });
    res.extensions_mut().insert(RouteKind::Native);
    res
}

/// `GET /voice/media/{provider}`: a carrier stream with its one-call token.
pub(crate) async fn media_socket(
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
    req: Request,
) -> Response {
    let Some((up, parts)) = upgrade(&state, req).await else {
        return missing_upgrade();
    };
    let token = query_param(parts.uri.query(), "token");
    let known = matches!(provider.as_str(), "twilio" | "telnyx" | "plivo");
    let call = if known {
        telephony::redeem_stream_token(token.as_deref())
    } else {
        None
    };
    let mut res = up.on_upgrade(move |socket| async move {
        match call {
            None => {
                answer_and_close(
                    socket,
                    vec![],
                    4001,
                    "Invalid or expired stream token".into(),
                )
                .await;
            }
            Some(call) => media_call::serve(state, socket, provider, call).await,
        }
    });
    res.extensions_mut().insert(RouteKind::Native);
    res
}

#[cfg(test)]
mod tests {
    #[test]
    fn body_limit_is_nodes_recorded_ceiling() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/voice_body_limit_fixture.json"))
                .expect("fixture parses");
        assert_eq!(
            fixture["maxStringLength"].as_u64(),
            Some(super::NODE_BODY_LIMIT as u64)
        );
        // The recorded statuses, not only the recorded number, must put the
        // inclusive edge at the constant: limit and below reach the handler,
        // limit + 1 does not, on both body paths.
        let limit = super::NODE_BODY_LIMIT as u64;
        let cases = fixture["cases"].as_array().expect("fixture cases");
        for route in ["/json", "/text"] {
            for bytes in [limit, limit + 1] {
                let case = cases
                    .iter()
                    .find(|c| c["route"] == route && c["bytes"].as_u64() == Some(bytes))
                    .unwrap_or_else(|| panic!("fixture lacks {route} at {bytes} bytes"));
                assert_eq!(
                    case["status"].as_u64() == Some(200),
                    bytes <= limit,
                    "{route} at {bytes} bytes"
                );
            }
        }
    }
}
