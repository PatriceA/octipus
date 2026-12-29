//! The socket end of a voice conversation: `openConversation` and the
//! conversation half of the message handlers in src/api/voice-ws.ts, with
//! the lane-backed dependencies of `VoiceSession`.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::future::BoxFuture;
use futures_util::{SinkExt as _, StreamExt as _};
use octipus_models::registry::ModelConfigRow;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::assistant::TurnEvent;
use super::conversation::{Conversation, ConversationDeps, Ears, LiveIo, Options};
use super::engines::{self, LaneError, SpeechReq, SpeechStream};
use super::speech::{self, Dir, Kind, Speech};
use super::{Talk, VOICE_SOCKETS, may_speak_in, query_param};
use crate::AppState;
use crate::gateway::{Outbound, USER_CHANGED_CLOSE_CODE, UserChanges};
use crate::routes::settings::ctx;

/// `Number(value)` of a setting or a query value.
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) if s.trim().is_empty() => 0.0,
        Value::String(s) => s.trim().parse().unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

fn lane_message(e: LaneError, dir: Dir) -> String {
    match e {
        LaneError::NotConfigured => dir.not_configured().to_owned(),
        LaneError::Failed(m) => m,
    }
}

/// The lane-backed `VoiceSessionDeps` of one socket.
struct Deps {
    state: Arc<AppState>,
    user: String,
    session: String,
    hosted: bool,
    stt: Option<String>,
    tts: Option<String>,
    silence_ms: u32,
    /// The chat exists (`request.sessionId` is set from then on).
    exists: Mutex<bool>,
    /// The live engine's row: what it heard is counted against it.
    live_row: Mutex<Option<ModelConfigRow>>,
}

impl Deps {
    /// `current()`: the chat's id once it exists; a chat that turned out
    /// not to be the caller's ends the request.
    async fn current(&self) -> Result<Option<String>, String> {
        if *self.exists.lock().unwrap_or_else(PoisonError::into_inner) {
            return Ok(Some(self.session.clone()));
        }
        let db = self.state.db().map_err(|e| e.to_string())?;
        let now: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1::uuid)")
                .bind(&self.session)
                .fetch_one(db)
                .await
                .map_err(|e| e.to_string())?;
        if !now {
            return Ok(None);
        }
        if !may_speak_in(db, &self.user, &self.session)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("Session not found".into());
        }
        *self.exists.lock().unwrap_or_else(PoisonError::into_inner) = true;
        Ok(Some(self.session.clone()))
    }

    fn req<'a>(&'a self, session: Option<&'a str>, overriding: Option<&'a str>) -> SpeechReq<'a> {
        SpeechReq {
            user: Some(&self.user),
            session,
            overriding,
            allow_hosted: self.hosted,
        }
    }

    async fn resolve(&self) -> Result<Ears, String> {
        let session = self.current().await?;
        let sp = Speech::new(&self.state).map_err(|e| e.to_string())?;
        let req = self.req(session.as_deref(), self.stt.as_deref());
        let row = sp
            .pick_for(Dir::Stt, &req)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|(e, _)| e)?;
        let live = sp
            .live_protocol(&row, Some(f64::from(self.silence_ms)))
            .await?
            .map(|proto| {
                let (up, up_rx) = mpsc::unbounded_channel();
                LiveIo {
                    up,
                    manual_turns: proto.manual_turns(),
                    pieces: super::live::open(proto, up_rx),
                }
            });
        let name = speech::engine_kind(&row)
            .map_or("", Kind::as_str)
            .to_owned();
        let local = speech::stays_local(&row);
        *self.live_row.lock().unwrap_or_else(PoisonError::into_inner) = Some(row);
        Ok(Ears { name, local, live })
    }

    async fn hear(&self, wav: Vec<u8>, interim: bool) -> Result<String, String> {
        let session = self.current().await?;
        let sp = Speech::new(&self.state).map_err(|e| e.to_string())?;
        let req = self.req(session.as_deref(), self.stt.as_deref());
        sp.transcribe_with_lane(&wav, &req, Some("wav"), interim)
            .await
            .map_err(|e| e.to_string())?
            .map(|h| h.text)
            .map_err(|e| lane_message(e, Dir::Stt))
    }

    async fn keep(&self) -> bool {
        let row = self
            .live_row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(row) = row else { return true };
        let Ok(session) = self.current().await else {
            return false;
        };
        let Ok(sp) = Speech::new(&self.state) else {
            return false;
        };
        matches!(sp.refusal(&row, session.as_deref()).await, Ok(None))
    }

    async fn warm(&self) -> Result<(), String> {
        let session = self.current().await?;
        let sp = Speech::new(&self.state).map_err(|e| e.to_string())?;
        sp.warm_up(&self.req(session.as_deref(), self.stt.as_deref()))
            .await
    }

    async fn say(&self, text: String) -> Result<SpeechStream, String> {
        let session = self.current().await?;
        let req = self.req(session.as_deref(), self.tts.as_deref());
        engines::stream_speech_with_lane(&self.state, &text, &req)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| lane_message(e, Dir::Tts))
    }

    async fn heard(&self, seconds: u64) {
        let row = self
            .live_row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (Some(row), true) = (row, seconds > 0) else {
            return;
        };
        let session = self.current().await.ok().flatten();
        if let Ok(sp) = Speech::new(&self.state) {
            let mut units = Map::new();
            units.insert("seconds".into(), seconds.into());
            sp.record_usage(
                &row,
                true,
                &self.req(session.as_deref(), None),
                units,
                false,
            )
            .await;
        }
    }
}

/// [`ConversationDeps`] over an `Arc<Deps>`.
struct Shared(Arc<Deps>);

impl ConversationDeps for Shared {
    fn resolve_stt(&self) -> BoxFuture<'static, Result<Ears, String>> {
        let d = Arc::clone(&self.0);
        Box::pin(async move { d.resolve().await })
    }
    fn may_keep_listening(&self) -> BoxFuture<'static, bool> {
        let d = Arc::clone(&self.0);
        Box::pin(async move { d.keep().await })
    }
    fn transcribe(
        &self,
        wav: Vec<u8>,
        interim: bool,
    ) -> BoxFuture<'static, Result<String, String>> {
        let d = Arc::clone(&self.0);
        Box::pin(async move { d.hear(wav, interim).await })
    }
    fn speak(&self, text: String) -> BoxFuture<'static, Result<SpeechStream, String>> {
        let d = Arc::clone(&self.0);
        Box::pin(async move { d.say(text).await })
    }
    fn warm_up(&self) -> BoxFuture<'static, Result<(), String>> {
        let d = Arc::clone(&self.0);
        Box::pin(async move { d.warm().await })
    }
    fn record_heard(&self, seconds: u64) -> BoxFuture<'static, ()> {
        let d = Arc::clone(&self.0);
        Box::pin(async move { d.heard(seconds).await })
    }
}

fn close_frame(code: u16, reason: &str) -> Message {
    // `message.slice(0, 100)`.
    let reason = engines::js_head(reason, 100).to_owned();
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// `openConversation`, then the socket's life.
#[allow(clippy::too_many_lines)] // the open, the frames and the close, as voice-ws.ts
pub(super) async fn converse(
    state: Arc<AppState>,
    socket: WebSocket,
    t: Talk,
    query: Option<&str>,
) {
    let (mut tx, mut rx) = socket.split();
    let refuse = |message: String| {
        vec![
            Message::Text(
                json!({ "type": "error", "message": message })
                    .to_string()
                    .into(),
            ),
            close_frame(4002, &message),
        ]
    };
    // The settings a conversation reads before it starts.
    let opened = async {
        let c = ctx(&state).await.map_err(|e| e.to_string())?;
        let silence_param =
            query_param(query, "silence").map_or(0.0, |s| js_number(&Value::String(s)));
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let silence_ms = if silence_param.is_finite() && silence_param > 0.0 {
            silence_param.clamp(300.0, 3000.0) as u32
        } else {
            let v = js_number(
                &c.get("voice.endpointSilenceMs")
                    .await
                    .map_err(|e| e.to_string())?,
            );
            if v.is_finite() {
                v.clamp(300.0, 3000.0) as u32
            } else {
                700
            }
        };
        let barge_in =
            c.get("voice.bargeIn").await.map_err(|e| e.to_string())? != Value::Bool(false);
        let deps = Arc::new(Deps {
            state: Arc::clone(&state),
            user: t.user.clone(),
            session: t.session.clone(),
            hosted: t.hosted,
            stt: t.stt.clone(),
            tts: t.tts.clone(),
            silence_ms,
            exists: Mutex::new(t.exists),
            live_row: Mutex::new(None),
        });
        // Speaking needs a Speech engine; without one the conversation still listens.
        let speak = if query_param(query, "speak").as_deref() == Some("0") {
            false
        } else {
            let session = deps.current().await?;
            let sp = Speech::new(&state).map_err(|e| e.to_string())?;
            let req = deps.req(session.as_deref(), deps.tts.as_deref());
            matches!(sp.pick_for(Dir::Tts, &req).await, Ok(Ok(_)))
        };
        Ok::<_, String>((deps, silence_ms, barge_in, speak))
    };
    let (deps, silence_ms, barge_in, speak) = match opened.await {
        Ok(v) => v,
        Err(message) => {
            for m in refuse(message) {
                let _ = tx.send(m).await;
            }
            return;
        }
    };
    // user-sockets.ts `trackUserSocket`: a deactivation closes this socket.
    let socket_id = VOICE_SOCKETS.fetch_add(1, Ordering::Relaxed);
    let (revoke_tx, mut revoke) = mpsc::unbounded_channel();
    let unmarked = UserChanges::default();
    let changes = state
        .gateway()
        .map_or(&unmarked, |g| g.user_changes().as_ref());
    if !state
        .browser_bridge()
        .track_unless_changed(socket_id, &t.user, revoke_tx, changes, t.mark)
    {
        let _ = tx
            .send(close_frame(USER_CHANGED_CLOSE_CODE, "Account changed"))
            .await;
        return;
    }
    // What the conversation sends goes out in order through one writer.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            let close = matches!(m, Message::Close(_));
            if tx.send(m).await.is_err() || close {
                break;
            }
        }
    });
    let sink_tx = out_tx.clone();
    let conversation = Conversation::new(
        Options {
            user_id: t.user.clone(),
            session_id: t.session.clone(),
            speak,
            wav: query_param(query, "audio").as_deref() == Some("wav"),
            silence_ms,
            barge_in,
            partials: query_param(query, "partials").as_deref() != Some("0"),
        },
        Arc::new(Shared(deps)),
        Box::new(move |frame, binary| {
            let _ = sink_tx.send(Message::Text(frame.to_string().into()));
            if let Some(b) = binary {
                let _ = sink_tx.send(Message::Binary(b.into()));
            }
        }),
    );
    if let Err(message) = conversation.start().await {
        state.browser_bridge().untrack(socket_id);
        conversation.close().await;
        for m in refuse(message) {
            let _ = out_tx.send(m);
        }
        drop(out_tx);
        let _ = writer.await;
        return;
    }
    let tokens = state.gateway().map(|gw| {
        let weak = Arc::downgrade(&conversation);
        let handler: octipus_agent::hub::Handler = Arc::new(move |e| {
            if let Some(c) = weak.upgrade() {
                c.on_event(&TurnEvent {
                    kind: e.event.kind.clone(),
                    session_id: e.event.session_id.clone(),
                    user_id: e.event.user_id.clone(),
                    payload: e.event.payload.clone(),
                });
            }
        });
        let bus = gw.hub().bus();
        [
            "chat.delta",
            "chat.response",
            "chat.error",
            "chat.message",
            "voice.speak",
        ]
        .map(|kind| bus.subscribe(kind, Arc::clone(&handler)))
    });
    tracing::debug!(userId = %t.user, sessionId = %t.session, speak, "voice conversation opened");
    loop {
        tokio::select! {
            msg = rx.next() => match msg {
                Some(Ok(Message::Binary(b))) => conversation.push_audio(&b),
                Some(Ok(Message::Text(text))) => {
                    let c: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    match c["type"].as_str() {
                        Some("interrupt") => conversation.interrupt(),
                        Some("expect_reply") => conversation.expect_reply(),
                        Some("say") => {
                            if let Some(text) = c["text"].as_str() {
                                conversation.say(engines::js_head(text, 5000));
                            }
                        }
                        Some("playback") if c["state"] == "ended" => conversation.playback_ended(),
                        Some("stop") => {
                            let _ = out_tx.send(close_frame(1000, "done"));
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            Some(Outbound::Close(code, reason)) = revoke.recv() => {
                let _ = out_tx.send(close_frame(code, &reason));
                break;
            }
        }
    }
    state.browser_bridge().untrack(socket_id);
    if let (Some(gw), Some(tokens)) = (state.gateway(), tokens) {
        for t in tokens {
            gw.hub().bus().unsubscribe(t);
        }
    }
    conversation.close().await;
    drop(conversation);
    drop(out_tx);
    // Wait for the writer to flush (a close the client already sent ends it at once).
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), writer).await;
}
