//! The hosting side of the sealed federation WebSocket.
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};

use axum::extract::{
    ConnectInfo, FromRequestParts, Request, State,
    ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use super::super::{
    host_links::{Open, Pending},
    host_ops,
    host_virtual::Virtuals,
};
use super::{
    B64, CLOSE_AUTH, CLOSE_FORBIDDEN, CLOSE_LIMIT, CLOSE_NORMAL, CLOSE_PROTOCOL, Handshake, Hs,
    Identity, MAX_HANDSHAKE_FRAME_BYTES, NONCE_BYTES, PROTOCOL_VERSION, Sealer, SecureRandom,
    SystemRandom, X25519, b64_len, close_reason, derive_keys, instance_id_of, now_ms, plain,
    radix36, sealed_wire_limit, verify_ed25519,
};
use crate::pipeline::client_ip::{client_ip, header, parse_trusted};
use crate::pipeline::{on_artifact_host, settings::Settings};
use crate::{AppState, RouteKind};

const TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn socket(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let Some(native) = state.native.as_ref() else {
        return missing();
    };
    let settings = tokio::time::timeout(TIMEOUT, native.settings().current())
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| Arc::new(Settings::resolve(&[], native.settings().env())));
    if on_artifact_host(native.settings().env(), &settings, &req) {
        return missing();
    }
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let transport = transport(req.headers(), peer, &settings);
    let frame_cap = super::super::host_frame_limit(&settings);
    let (mut parts, _) = req.into_parts();
    let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
        return missing();
    };
    let mut res = upgrade
        .max_message_size(sealed_wire_limit(frame_cap))
        .max_frame_size(sealed_wire_limit(frame_cap))
        .on_upgrade(move |mut ws| async move {
            let code = match serve(&state, &settings, &mut ws, transport, frame_cap).await {
                Hs::Closed(_, _) => return,
                Hs::Fail(code, reason) => (code, reason),
            };
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                ws.send(Message::Close(Some(CloseFrame {
                    code: code.0,
                    reason: close_reason(&code.1).into(),
                }))),
            )
            .await;
        });
    res.extensions_mut().insert(RouteKind::Native);
    res
}

use super::{Engine, EphemeralPrivateKey};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn missing() -> Response {
    crate::pipeline::json_response(StatusCode::NOT_FOUND, &json!({"error":"Not found"}))
}

fn mode(settings: &Settings) -> bool {
    matches!(
        settings
            .service
            .get("federation.mode")
            .and_then(Value::as_str),
        Some("both" | "host")
    )
}

fn normalize(addr: IpAddr) -> IpAddr {
    match addr {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(addr, IpAddr::V4),
        IpAddr::V4(_) => addr,
    }
}

fn transport(headers: &HeaderMap, peer: Option<IpAddr>, settings: &Settings) -> Option<IpAddr> {
    let trusted = parse_trusted(&settings.trusted_proxies).unwrap_or_default();
    let proxy = peer
        .map(normalize)
        .is_some_and(|p| trusted.iter().any(|net| net.contains(&p)));
    let ip = normalize(client_ip(headers, peer, &trusted)?.parse::<IpAddr>().ok()?);
    let lan = settings
        .service
        .get("federation.lanCidrs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let in_lan = parse_trusted(&lan).is_ok_and(|list| list.iter().any(|range| range.contains(&ip)));
    let known = !proxy || peer.map(normalize) != Some(ip);
    let tls = proxy
        && header(headers, "x-forwarded-proto")
            .as_deref()
            .is_some_and(|value| {
                let last = value.rsplit(',').next().unwrap_or_default().trim();
                last.eq_ignore_ascii_case("https") || last.eq_ignore_ascii_case("wss")
            });
    (known && in_lan || tls).then_some(ip)
}

fn fail(code: u16, reason: impl Into<String>) -> Hs {
    Hs::Fail(code, reason.into())
}

async fn text(ws: &mut WebSocket) -> Result<String, Hs> {
    loop {
        match ws.recv().await {
            Some(Ok(Message::Text(t))) => return Ok(t.to_string()),
            Some(Ok(Message::Binary(b))) => {
                return String::from_utf8(b.to_vec())
                    .map_err(|_| fail(CLOSE_AUTH, "Invalid UTF-8"));
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => {
                return Err(Hs::Closed(CLOSE_NORMAL, String::new()));
            }
            Some(Ok(_)) => {}
        }
    }
}

struct Authenticated {
    host: String,
    public_key: String,
    send: Sealer,
    recv: Sealer,
    _open: Open,
    close: tokio::sync::oneshot::Receiver<(u16, &'static str)>,
}

struct Challenge {
    own: Arc<Identity>,
    eph: EphemeralPrivateKey,
    public: String,
    nonce: Vec<u8>,
    app_version: String,
}

impl Challenge {
    fn new(own: Arc<Identity>) -> Result<Self, Hs> {
        let rng = SystemRandom::new();
        let err = |_| fail(CLOSE_AUTH, "randomness unavailable");
        let eph = EphemeralPrivateKey::generate(&X25519, &rng).map_err(err)?;
        let public = B64.encode(eph.compute_public_key().map_err(err)?.as_ref());
        let mut nonce = vec![0u8; NONCE_BYTES];
        rng.fill(&mut nonce).map_err(err)?;
        Ok(Self {
            own,
            eph,
            public,
            nonce,
            app_version: crate::routes::plugin_market::index::app_version()
                .chars()
                .take(64)
                .collect(),
        })
    }

    fn hello(&self) -> Value {
        json!({"v":PROTOCOL_VERSION,"type":"hello","body":{
            "protocol":PROTOCOL_VERSION,"instanceId":self.own.instance_id,"publicKey":self.own.public_spki_b64,
            "nonce":B64.encode(&self.nonce),"ts":now_ms(),"eph":self.public,"appVersion":self.app_version,
        }})
    }

    #[allow(clippy::too_many_lines)]
    async fn accept(
        self,
        state: &AppState,
        ws: &mut WebSocket,
        pending: Pending,
    ) -> Result<Authenticated, Hs> {
        let raw = text(ws).await?;
        if raw.len() > MAX_HANDSHAKE_FRAME_BYTES {
            return Err(fail(CLOSE_LIMIT, "handshake frame too large"));
        }
        let hello = plain(&raw)?;
        let body = &hello["body"];
        if body["protocol"].as_u64() != Some(PROTOCOL_VERSION) {
            return Err(fail(
                CLOSE_PROTOCOL,
                format!("protocol mismatch: this install speaks {PROTOCOL_VERSION}"),
            ));
        }
        let malformed = || fail(CLOSE_AUTH, "malformed hello");
        if hello["type"] != "hello" || body.as_object().is_none_or(|o| o.len() != 8) {
            return Err(malformed());
        }
        let host = body["instanceId"]
            .as_str()
            .ok_or_else(malformed)?
            .to_owned();
        let public_key = body["publicKey"].as_str().ok_or_else(malformed)?.to_owned();
        let spki = b64_len(&body["publicKey"], 44).ok_or_else(malformed)?;
        let nonce = b64_len(&body["nonce"], NONCE_BYTES).ok_or_else(malformed)?;
        let peer = b64_len(&body["eph"], 32).ok_or_else(malformed)?;
        let sig = b64_len(&body["sig"], 64).ok_or_else(malformed)?;
        let time = body["ts"].as_u64().ok_or_else(malformed)?;
        let version = body["appVersion"]
            .as_str()
            .filter(|v| v.encode_utf16().count() <= 64)
            .ok_or_else(malformed)?;
        if instance_id_of(&spki) != host {
            return Err(fail(CLOSE_AUTH, "instance id does not match its key"));
        }
        if host == self.own.instance_id {
            return Err(fail(CLOSE_AUTH, "an install does not link to itself"));
        }
        if now_ms().abs_diff(time) > 60_000 {
            return Err(fail(CLOSE_AUTH, "stale timestamp"));
        }

        let nonce_text = body["nonce"].as_str().unwrap_or_default();
        let handshake = Handshake {
            fields: vec![
                PROTOCOL_VERSION.to_string(),
                B64.encode(&self.nonce),
                nonce_text.into(),
                self.own.instance_id.clone(),
                host.clone(),
                self.public,
                body["eph"].as_str().unwrap_or_default().into(),
                time.to_string(),
                self.app_version,
                version.into(),
            ],
            nonce_a: self.nonce,
            nonce_b: nonce,
        };
        if !verify_ed25519(&public_key, &handshake.transcript("visitor"), &sig) {
            return Err(fail(CLOSE_AUTH, "bad signature"));
        }
        let db = state
            .db()
            .map_err(|_| fail(CLOSE_FORBIDDEN, "federation unavailable"))?;
        let nonce_key = format!(
            "federation:nonce:visitor:{host}:{}",
            B64.encode(&handshake.nonce_b)
        );
        let stored = sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, '1', now() + interval '120 seconds')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
             WHERE kv_store.expires_at <= now()")
            .bind(nonce_key).execute(db).await.map_err(|_| fail(CLOSE_AUTH, "could not record handshake nonce"))?;
        if stored.rows_affected() != 1 {
            return Err(fail(CLOSE_AUTH, "nonce replayed"));
        }
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM federation_instances WHERE instance_id = $1")
                .bind(&host)
                .fetch_optional(db)
                .await
                .map_err(|_| fail(CLOSE_FORBIDDEN, "federation unavailable"))?;
        if status.as_deref() == Some("blocked") {
            return Err(fail(CLOSE_FORBIDDEN, "instance blocked"));
        }
        if !hosting(state).await {
            return Err(fail(CLOSE_FORBIDDEN, "federation off"));
        }
        let (open, close) = pending
            .open(&host, status.as_deref() == Some("active"))
            .map_err(|err| fail(CLOSE_LIMIT, err))?;
        let (out, inc) =
            derive_keys(self.eph, &peer, &handshake).map_err(|err| fail(CLOSE_AUTH, err))?;
        let send = Sealer::new(&out, "host").map_err(|err| fail(CLOSE_AUTH, err))?;
        let recv = Sealer::new(&inc, "visitor").map_err(|err| fail(CLOSE_AUTH, err))?;
        let signature = B64.encode(self.own.sign(&handshake.transcript("host")));
        ws.send(Message::Text(
            json!({"v":PROTOCOL_VERSION,"type":"welcome","body":{"sig":signature}})
                .to_string()
                .into(),
        ))
        .await
        .map_err(|err| fail(CLOSE_AUTH, err.to_string()))?;
        Ok(Authenticated {
            host,
            public_key,
            send,
            recv,
            _open: open,
            close,
        })
    }
}

async fn hosting(state: &AppState) -> bool {
    let Some(native) = &state.native else {
        return false;
    };
    native
        .settings()
        .current()
        .await
        .is_some_and(|settings| mode(&settings))
}

async fn serve(
    state: &Arc<AppState>,
    settings: &Settings,
    ws: &mut WebSocket,
    ip: Option<IpAddr>,
    max_frame: usize,
) -> Hs {
    if !mode(settings) {
        return fail(CLOSE_FORBIDDEN, "federation off");
    }
    let Some(ip) = ip else {
        return fail(CLOSE_FORBIDDEN, "wss required outside federation.lanCidrs");
    };
    let pending = match state.federation_host.admit(ip) {
        Ok(pending) => pending,
        Err(err) => return fail(CLOSE_LIMIT, err),
    };
    let exchange = async {
        let own = state
            .federation_visitor()
            .pool
            .instance_identity()
            .await
            .map_err(|err| {
                tracing::warn!(%err, "Federation host identity unavailable");
                fail(CLOSE_FORBIDDEN, "federation unavailable")
            })?;
        let challenge = Challenge::new(own)?;
        ws.send(Message::Text(challenge.hello().to_string().into()))
            .await
            .map_err(|err| fail(CLOSE_AUTH, err.to_string()))?;
        challenge.accept(state, ws, pending).await
    };
    let mut link = match tokio::time::timeout(TIMEOUT, exchange).await {
        Ok(Ok(link)) => link,
        Ok(Err(err)) => return err,
        Err(_) => return fail(CLOSE_AUTH, "handshake timeout"),
    };
    let mut frames = VecDeque::new();
    let mut counter = 0;
    let Some(native) = &state.native else {
        return fail(CLOSE_FORBIDDEN, "federation unavailable");
    };
    let mut settings_updates = native.settings().changes();
    let (events, mut event_queue) = tokio::sync::mpsc::channel::<Value>(128);
    let mut virtuals = Virtuals::new(state, events);
    let mut sweep = tokio::time::interval(Duration::from_mins(1));
    loop {
        let raw = tokio::select! {
            _ = sweep.tick() => {
                virtuals.sweep();
                continue;
            }
            Some(mut event) = event_queue.recv() => {
                event["id"] = Value::String(format!("h{}", radix36(counter)));
                counter += 1;
                if let Err(err) = send(ws, &mut link.send, &event, max_frame, true).await {
                    return err;
                }
                continue;
            }
            close = &mut link.close => {
                let (code, reason) = close.unwrap_or((CLOSE_NORMAL, "closed"));
                return fail(code, reason);
            }
            changed = settings_updates.changed() => {
                if !changed || !hosting(state).await { return fail(CLOSE_FORBIDDEN, "federation off"); }
                continue;
            }
            message = text(ws) => match message { Ok(raw) => raw, Err(err) => return err },
        };
        let request = match decode(&mut link.recv, &raw, max_frame, &mut frames) {
            Ok(request) => request,
            Err(err) => return err,
        };
        if request["type"] == "result" {
            continue;
        }
        let Some(id) = request["id"]
            .as_str()
            .filter(|s| (1..=64).contains(&s.encode_utf16().count()))
        else {
            return fail(CLOSE_AUTH, "malformed request");
        };
        let answer = tokio::select! {
            close = &mut link.close => {
                let (code, reason) = close.unwrap_or((CLOSE_NORMAL, "closed"));
                return fail(code, reason);
            },
            outcome = host_ops::dispatch(state, &link.host, &link.public_key, ip, &request, &mut virtuals) => outcome,
        };
        let tag = format!("h{}", radix36(counter));
        counter += 1;
        let reply = match answer {
            Ok(body) => json!({"id":tag,"type":"result","re":id,"ok":true,"body":body}),
            Err(err) => {
                json!({"id":tag,"type":"result","re":id,"ok":false,"error":{"code":err.code,"message":err.message}})
            }
        };
        if let Err(err) = send(ws, &mut link.send, &reply, max_frame, false).await {
            return err;
        }
    }
}

async fn send(
    ws: &mut WebSocket,
    sealer: &mut Sealer,
    value: &Value,
    max_frame: usize,
    event: bool,
) -> Result<(), Hs> {
    let bytes = value.to_string();
    if bytes.len() > max_frame {
        return if event {
            Ok(())
        } else {
            Err(fail(CLOSE_LIMIT, "frame too large"))
        };
    }
    let wire = sealer
        .seal(bytes.as_bytes())
        .map_err(|err| fail(CLOSE_AUTH, err))?;
    match tokio::time::timeout(Duration::from_secs(5), ws.send(Message::Text(wire.into()))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(Hs::Closed(CLOSE_NORMAL, String::new())),
    }
}

fn decode(
    recv: &mut Sealer,
    raw: &str,
    max_frame: usize,
    frames: &mut VecDeque<Instant>,
) -> Result<Value, Hs> {
    let now = Instant::now();
    frames.retain(|at| now.duration_since(*at) < Duration::from_secs(1));
    if frames.len() >= 60 {
        return Err(fail(CLOSE_LIMIT, "frame rate exceeded"));
    }
    frames.push_back(now);
    let plain = recv.open(raw).map_err(|err| fail(CLOSE_AUTH, err))?;
    if plain.len() > max_frame {
        return Err(fail(CLOSE_LIMIT, "frame too large"));
    }
    serde_json::from_slice::<Map<String, Value>>(&plain)
        .map(Value::Object)
        .map_err(|_| fail(CLOSE_AUTH, "malformed message"))
}
