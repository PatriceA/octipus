//! The visitor's end of a peer link (docs/plans/federation-spec.md §4.1,
//! §5): the install identity (identity.ts), the sealed channel (seal.ts),
//! the guarded dialer and handshake (dialer.ts), one sealed link
//! (link.ts, visitor role) and the link pool (visitor-client.ts).
//!
//! Only the visitor role is here: this process dials hosts for its browser
//! connections' `remote.frame`s. Hosting stays Node's (`/federation` is
//! proxied).

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "host_socket.rs"]
pub(crate) mod host_socket;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use ring::{digest, hmac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::{WebSocketConfig, frame::coding::CloseCode};

/// The link protocol's major version.
const PROTOCOL_VERSION: u64 = 1;
/// Close codes (§5.4).
pub(crate) const CLOSE_NORMAL: u16 = 4000;
const CLOSE_AUTH: u16 = 4401;
pub(crate) const CLOSE_FORBIDDEN: u16 = 4403;
const CLOSE_PROTOCOL: u16 = 4409;
const CLOSE_LIMIT: u16 = 4429;
/// The floor of the send-queue cap (`SEND_QUEUE_CAP_BYTES`).
const SEND_QUEUE_CAP_BYTES: usize = 4 * 1024 * 1024;
/// How long a close frame may wait for a peer that stopped reading.
const CLOSE_FRAME_WAIT: Duration = Duration::from_secs(1);
/// Largest plain frame before `welcome`.
const MAX_HANDSHAKE_FRAME_BYTES: usize = 4096;
const NONCE_BYTES: usize = 32;
const INSTANCE_ID_LENGTH: usize = 26;
const HKDF_INFO: &str = "octipus-fed-1";
const TAG_BYTES: usize = 16;
/// How long the whole handshake may take, connect included.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Outbound frames per second a visitor sends on one link (below the host's 60).
const VISITOR_FRAMES_PER_SECOND: usize = 40;
const MAX_MISSED_PINGS: u32 = 3;
const RECONNECT_BASE_MS: f64 = 1_000.0;
const RECONNECT_MAX_MS: f64 = 60_000.0;
const STABLE_LINK: Duration = Duration::from_secs(30);
/// The DER prefix that wraps a raw 32-byte Ed25519 key into SPKI (RFC 8410).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A refused or failed request: `code` as on the wire (`link_closed`,
/// `timeout`, a host refusal) or `host_unreachable` for a failed dial.
#[derive(Debug, Clone)]
pub(crate) struct LinkError {
    pub(crate) code: String,
    pub(crate) message: String,
    /// The host's close code of a refused handshake (`DialError.closeCode`).
    close: Option<u16>,
}

impl LinkError {
    pub(super) fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            close: None,
        }
    }

    /// A `DialError`: the host could not be reached.
    fn dial(message: impl std::fmt::Display, close: Option<u16>) -> Self {
        Self {
            code: "host_unreachable".into(),
            message: format!("The host could not be reached: {message}"),
            close,
        }
    }
}

// ── identity (identity.ts) ───────────────────────────────────────────────

/// The install's Ed25519 identity.
pub(crate) struct Identity {
    pub(crate) instance_id: String,
    public_spki_b64: String,
    key: Ed25519KeyPair,
}

/// RFC 4648 base32, lowercase, unpadded.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for &b in bytes {
        buffer = (buffer << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            out.push(char::from(ALPHABET[((buffer >> (bits - 5)) & 31) as usize]));
            bits -= 5;
        }
        buffer &= (1 << bits) - 1;
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((buffer << (5 - bits)) & 31) as usize]));
    }
    out
}

/// `instanceIdOf`: `base32(sha256(spki))[:26]`.
pub(crate) fn instance_id_of(spki: &[u8]) -> String {
    let mut id = base32(&Sha256::digest(spki));
    id.truncate(INSTANCE_ID_LENGTH);
    id
}

impl Identity {
    /// `identityFromPrivateKeyPem`: a PKCS8 PEM Ed25519 key.
    pub(crate) fn from_pem(pem: &str) -> Result<Self, String> {
        let body: String = pem
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect::<String>()
            .split_whitespace()
            .collect();
        let der = B64
            .decode(body)
            .map_err(|_| "federation.identity is not a PEM key".to_owned())?;
        let key = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
            .map_err(|_| "federation.identity is not an Ed25519 key".to_owned())?;
        let mut spki = ED25519_SPKI_PREFIX.to_vec();
        spki.extend_from_slice(key.public_key().as_ref());
        Ok(Self {
            instance_id: instance_id_of(&spki),
            public_spki_b64: B64.encode(&spki),
            key,
        })
    }

    pub(super) fn generate_pem() -> Result<octipus_core::config::Secret, String> {
        // PKCS#8 PrivateKeyInfo containing the Ed25519 seed (RFC 8410).
        let mut der = [0u8; 48];
        der[..16].copy_from_slice(&[
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ]);
        SystemRandom::new()
            .fill(&mut der[16..])
            .map_err(|_| "federation identity generation failed")?;
        let body = B64.encode(der);
        der.fill(0);
        Ok(octipus_core::config::Secret::new(format!(
            "-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----"
        )))
    }

    pub(crate) fn sign(&self, bytes: &[u8]) -> Vec<u8> {
        self.key.sign(bytes).as_ref().to_vec()
    }
}

/// `verifyEd25519` with an SPKI DER key (base64).
fn verify_ed25519(spki_b64: &str, bytes: &[u8], sig: &[u8]) -> bool {
    let Ok(spki) = B64.decode(spki_b64) else {
        return false;
    };
    let Some(raw) = spki.strip_prefix(&ED25519_SPKI_PREFIX[..]) else {
        return false;
    };
    sig.len() == 64
        && signature::UnparsedPublicKey::new(&signature::ED25519, raw)
            .verify(bytes, sig)
            .is_ok()
}

// ── seal (seal.ts) ───────────────────────────────────────────────────────

/// `transcript`: each field as a 4-byte big-endian length and its UTF-8.
fn transcript(fields: &[String]) -> Vec<u8> {
    let mut out = vec![];
    for f in fields {
        #[allow(clippy::cast_possible_truncation)] // handshake fields are short
        out.extend_from_slice(&(f.len() as u32).to_be_bytes());
        out.extend_from_slice(f.as_bytes());
    }
    out
}

/// Everything a handshake binds (`HandshakeFields`), in transcript order.
struct Handshake {
    fields: Vec<String>,
    nonce_a: Vec<u8>,
    nonce_b: Vec<u8>,
}

impl Handshake {
    fn transcript(&self, label: &str) -> Vec<u8> {
        let mut all = vec![label.to_owned()];
        all.extend(self.fields.iter().cloned());
        transcript(&all)
    }
}

/// HKDF output length for ring.
struct Len(usize);
impl ring::hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// `deriveLinkKeys` on the visitor side: (host → visitor, visitor → host).
fn derive_keys(
    own: EphemeralPrivateKey,
    peer_raw: &[u8],
    h: &Handshake,
) -> Result<([u8; 32], [u8; 32]), String> {
    if peer_raw.len() != 32 {
        return Err("peer ephemeral key must be 32 bytes".into());
    }
    let mut salt = h.nonce_a.clone();
    salt.extend_from_slice(&h.nonce_b);
    let mut info = HKDF_INFO.as_bytes().to_vec();
    info.extend_from_slice(&Sha256::digest(h.transcript("keys")));
    agreement::agree_ephemeral(own, &UnparsedPublicKey::new(&X25519, peer_raw), |shared| {
        if shared.iter().all(|b| *b == 0) {
            return Err("degenerate X25519 shared secret".to_owned());
        }
        let prk = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, &salt).extract(shared);
        let mut okm = [0u8; 64];
        prk.expand(&[&info], Len(64))
            .and_then(|o| o.fill(&mut okm))
            .map_err(|_| "key derivation failed".to_owned())?;
        let (mut h2v, mut v2h) = ([0u8; 32], [0u8; 32]);
        h2v.copy_from_slice(&okm[..32]);
        v2h.copy_from_slice(&okm[32..]);
        Ok((h2v, v2h))
    })
    .map_err(|_| "degenerate X25519 shared secret".to_owned())?
}

fn nonce_for(seq: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&seq.to_be_bytes());
    Nonce::assume_unique_for_key(n)
}

fn aad(from: &str, seq: u64) -> Vec<u8> {
    let mut a = format!("{HKDF_INFO}|{from}|").into_bytes();
    a.extend_from_slice(&seq.to_be_bytes());
    a
}

/// One direction of a `SealedChannel`.
struct Sealer {
    key: LessSafeKey,
    seq: u64,
    /// The role whose frames this direction carries.
    from: &'static str,
}

impl Sealer {
    fn new(key: &[u8; 32], from: &'static str) -> Result<Self, String> {
        let key = UnboundKey::new(&CHACHA20_POLY1305, key).map_err(|_| "bad link key")?;
        Ok(Self {
            key: LessSafeKey::new(key),
            seq: 0,
            from,
        })
    }

    /// `seal`: the next frame of this direction, as on the wire.
    fn seal(&mut self, plaintext: &[u8]) -> Result<String, String> {
        let s = self.seq;
        self.seq += 1;
        let mut buf = plaintext.to_vec();
        self.key
            .seal_in_place_append_tag(nonce_for(s), Aad::from(aad(self.from, s)), &mut buf)
            .map_err(|_| "seal failed")?;
        Ok(json!({ "v": PROTOCOL_VERSION, "s": s, "c": B64.encode(buf) }).to_string())
    }

    /// `open`: the peer's next frame; only the expected sequence number.
    fn open(&mut self, raw: &str) -> Result<Vec<u8>, String> {
        let frame: Map<String, Value> =
            serde_json::from_str(raw).map_err(|_| "malformed sealed frame")?;
        let well_formed = frame.len() == 3
            && frame.get("v").and_then(Value::as_u64) == Some(PROTOCOL_VERSION)
            && frame
                .get("c")
                .and_then(Value::as_str)
                .is_some_and(|c| !c.is_empty());
        let s = frame.get("s").and_then(Value::as_u64);
        let (true, Some(s)) = (well_formed, s) else {
            return Err("malformed sealed frame".into());
        };
        if s != self.seq {
            return Err(format!(
                "out-of-order frame: expected {}, got {s}",
                self.seq
            ));
        }
        let mut buf = B64
            .decode(frame["c"].as_str().unwrap_or_default())
            .map_err(|_| "malformed sealed frame")?;
        if buf.len() < TAG_BYTES {
            return Err("malformed sealed frame".into());
        }
        let len = self
            .key
            .open_in_place(nonce_for(s), Aad::from(aad(self.from, s)), &mut buf)
            .map_err(|_| "sealed frame failed authentication")?
            .len();
        buf.truncate(len);
        self.seq += 1;
        Ok(buf)
    }
}

// ── the dialer (dialer.ts) ───────────────────────────────────────────────

/// `parseAddressList` + `addressInList`: single addresses or CIDRs.
fn in_lan(lan: &[String], ip: IpAddr) -> bool {
    lan.iter().any(|entry| {
        entry
            .parse::<ipnet::IpNet>()
            .map(|n| n.contains(&ip))
            .or_else(|_| entry.parse::<IpAddr>().map(|a| a == ip))
            .unwrap_or(false)
    })
}

/// `vetDialTarget`: the URL and the one address the socket connects to.
async fn vet(raw: &str, lan: &[String]) -> Result<(url::Url, SocketAddr), LinkError> {
    let refuse = |m: String| Err(LinkError::dial(m, None));
    let Ok(url) = url::Url::parse(raw) else {
        return refuse(format!("Not a URL: {raw}"));
    };
    let secure = match url.scheme() {
        "wss" => true,
        "ws" => false,
        s => return refuse(format!("A peer link is ws:// or wss://, not {s}:")),
    };
    if !url.username().is_empty() || url.password().is_some() {
        return refuse("A peer URL carries no credentials".into());
    }
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    if octipus_models::ssrf::non_standard_ip_literal(&host) {
        return refuse(format!("Ambiguous IP literal not allowed: {host}"));
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if secure { 443 } else { 80 });
    let addresses: Vec<IpAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(a) => a.map(|s| s.ip()).collect(),
            Err(err) => return refuse(format!("Could not resolve {host}: {err}")),
        },
    };
    let Some(&first) = addresses.first() else {
        return refuse(format!("Could not resolve {host}"));
    };
    for ip in &addresses {
        if octipus_models::ssrf::is_private_ip(*ip) && !in_lan(lan, *ip) {
            return refuse(format!(
                "{host} resolves to {ip}, a private or reserved address outside federation.lanCidrs"
            ));
        }
    }
    if !secure && !in_lan(lan, first) {
        return refuse(format!(
            "Plain ws:// is allowed only inside federation.lanCidrs; use wss:// for {host}"
        ));
    }
    Ok((url, SocketAddr::new(first, port)))
}

/// `sealedWireLimit`.
fn sealed_wire_limit(max_frame_bytes: usize) -> usize {
    (max_frame_bytes + 16).div_ceil(3) * 4 + 256
}

/// `sendQueueCap`: 4 MiB, or room for two of the largest sealed frames.
fn send_queue_cap(max_frame_bytes: usize) -> usize {
    SEND_QUEUE_CAP_BYTES.max(2 * sealed_wire_limit(max_frame_bytes))
}

/// What a link needs from the pool's settings.
#[derive(Clone)]
pub(crate) struct DialOptions {
    pub(crate) lan: Vec<String>,
    pub(crate) max_frame_bytes: usize,
    pub(crate) heartbeat: Duration,
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn b64_len(v: &Value, bytes: usize) -> Option<Vec<u8>> {
    let s = v.as_str()?;
    let d = B64.decode(s).ok()?;
    (d.len() == bytes).then_some(d)
}

/// `dialPeer`: open the pinned socket and run the visitor half of the
/// handshake against `expected` (the invite's fingerprint).
async fn dial_peer(
    raw_url: &str,
    expected: &str,
    identity: &Identity,
    opts: &DialOptions,
) -> Result<(Socket, Sealer, Sealer, String), LinkError> {
    let (url, addr) = vet(raw_url, &opts.lan).await?;
    let attempt = async {
        let tcp = tokio::net::TcpStream::connect(addr).await.map_err(|e| {
            LinkError::dial(
                format!("Could not open {}: {e}", url.origin().ascii_serialization()),
                None,
            )
        })?;
        let request = url
            .as_str()
            .into_client_request()
            .map_err(|e| LinkError::dial(e, None))?;
        let limit = sealed_wire_limit(opts.max_frame_bytes);
        let config = WebSocketConfig::default()
            .max_message_size(Some(limit))
            .max_frame_size(Some(limit));
        // No redirect is followed: tungstenite fails on any non-101 answer.
        let (mut ws, _) =
            tokio_tungstenite::client_async_tls_with_config(request, tcp, Some(config), None)
                .await
                .map_err(|e| {
                    LinkError::dial(
                        format!("Could not open {}: {e}", url.origin().ascii_serialization()),
                        None,
                    )
                })?;
        match handshake(&mut ws, expected, identity).await {
            Ok((recv, send, public_key)) => Ok((ws, recv, send, public_key)),
            // The host closed the handshake: its code is its refusal.
            Err(Hs::Closed(code, reason)) => Err(LinkError::dial(
                format!("Host closed the handshake: {code} {reason}"),
                Some(code),
            )),
            Err(Hs::Fail(code, reason)) => {
                let _ = ws
                    .close(Some(CloseFrame {
                        code: CloseCode::from(code),
                        reason: close_reason(&reason).into(),
                    }))
                    .await;
                Err(LinkError::dial(
                    format!("Handshake with {raw_url} failed: {reason}"),
                    None,
                ))
            }
        }
    };
    tokio::time::timeout(DIAL_TIMEOUT, attempt)
        .await
        .unwrap_or_else(|_| {
            Err(LinkError::dial(
                format!("Handshake with {raw_url} failed: handshake timeout"),
                None,
            ))
        })
}

/// Why a handshake ended: the host closed it (its code and reason), or we
/// refuse (the code we close with, the reason).
enum Hs {
    Closed(u16, String),
    Fail(u16, String),
}

/// `closeReason`: at most 123 bytes of UTF-8, never splitting a character.
fn close_reason(reason: &str) -> &str {
    let mut end = reason.len().min(123);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    &reason[..end]
}

/// The next pre-`welcome` frame.
async fn next_plain(ws: &mut Socket) -> Result<Map<String, Value>, Hs> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) => return plain(t.as_str()),
            Some(Ok(Message::Binary(b))) => return plain(&String::from_utf8_lossy(&b)),
            Some(Ok(Message::Close(c))) => {
                return Err(c.map_or(Hs::Closed(1005, String::new()), |c| {
                    Hs::Closed(u16::from(c.code), c.reason.to_string())
                }));
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(Hs::Fail(CLOSE_AUTH, format!("socket error: {e}"))),
            None => return Err(Hs::Closed(1006, String::new())),
        }
    }
}

/// The handshake proper.
async fn handshake(
    ws: &mut Socket,
    expected: &str,
    identity: &Identity,
) -> Result<(Sealer, Sealer, String), Hs> {
    let fail = |m: &str| Err(Hs::Fail(CLOSE_AUTH, m.to_owned()));
    let rng_fail = |_| Hs::Fail(CLOSE_AUTH, "rng".to_owned());
    let hello = next_plain(ws).await?;
    if hello["body"].get("protocol").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
        return Err(Hs::Fail(
            CLOSE_PROTOCOL,
            format!("protocol mismatch: this install speaks {PROTOCOL_VERSION}"),
        ));
    }
    let body = &hello["body"];
    let host_id = body["instanceId"].as_str().unwrap_or_default().to_owned();
    let host_key = body["publicKey"].as_str().unwrap_or_default().to_owned();
    let (Some(nonce_a), Some(host_eph), Some(spki)) = (
        b64_len(&body["nonce"], NONCE_BYTES),
        b64_len(&body["eph"], 32),
        b64_len(&body["publicKey"], 44),
    ) else {
        return fail("expected the host hello");
    };
    let host_version = body["appVersion"].as_str().unwrap_or_default().to_owned();
    if hello["type"] != "hello"
        || body.as_object().is_none_or(|b| b.len() != 7)
        || body["ts"].as_u64().is_none()
        || host_version.chars().count() > 64
    {
        return fail("expected the host hello");
    }
    if host_id != expected || instance_id_of(&spki) != expected {
        return fail("host fingerprint does not match the pinned instance");
    }
    let rng = SystemRandom::new();
    let eph = EphemeralPrivateKey::generate(&X25519, &rng).map_err(rng_fail)?;
    let eph_pub = eph.compute_public_key().map_err(rng_fail)?;
    let mut nonce_b = [0u8; NONCE_BYTES];
    rng.fill(&mut nonce_b).map_err(rng_fail)?;
    let ts = now_ms();
    let version: String = octipus_core::install::version().chars().take(64).collect();
    let h = Handshake {
        fields: vec![
            PROTOCOL_VERSION.to_string(),
            B64.encode(&nonce_a),
            B64.encode(nonce_b),
            host_id.clone(),
            identity.instance_id.clone(),
            B64.encode(&host_eph),
            B64.encode(eph_pub.as_ref()),
            ts.to_string(),
            host_version,
            version.clone(),
        ],
        nonce_a,
        nonce_b: nonce_b.to_vec(),
    };
    let sig = identity.sign(&h.transcript("visitor"));
    let visitor_hello = json!({ "v": PROTOCOL_VERSION, "type": "hello", "body": {
        "protocol": PROTOCOL_VERSION,
        "instanceId": identity.instance_id,
        "publicKey": identity.public_spki_b64,
        "nonce": h.fields[2],
        "ts": ts,
        "eph": h.fields[6],
        "appVersion": version,
        "sig": B64.encode(sig),
    }});
    ws.send(Message::text(visitor_hello.to_string()))
        .await
        .map_err(|e| Hs::Fail(CLOSE_AUTH, format!("socket error: {e}")))?;
    let welcome = next_plain(ws).await?;
    let sig = b64_len(&welcome["body"]["sig"], 64);
    let Some(sig) = sig.filter(|_| {
        welcome["type"] == "welcome" && welcome["body"].as_object().is_some_and(|b| b.len() == 1)
    }) else {
        return fail("expected the host welcome");
    };
    if !verify_ed25519(&host_key, &h.transcript("host"), &sig) {
        return fail("host signature does not verify");
    }
    let (h2v, v2h) = derive_keys(eph, &host_eph, &h).map_err(|e| Hs::Fail(CLOSE_AUTH, e))?;
    let recv = Sealer::new(&h2v, "host").map_err(|e| Hs::Fail(CLOSE_AUTH, e))?;
    let send = Sealer::new(&v2h, "visitor").map_err(|e| Hs::Fail(CLOSE_AUTH, e))?;
    Ok((recv, send, host_key))
}

/// A plain pre-`welcome` frame `{ v: 1, type, body }`.
fn plain(raw: &str) -> Result<Map<String, Value>, Hs> {
    let auth = |m: &str| Hs::Fail(CLOSE_AUTH, m.to_owned());
    if raw.len() > MAX_HANDSHAKE_FRAME_BYTES {
        return Err(auth("handshake frame too large"));
    }
    let frame: Map<String, Value> =
        serde_json::from_str(raw).map_err(|_| auth("malformed handshake frame"))?;
    if frame.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
        return Err(Hs::Fail(
            CLOSE_PROTOCOL,
            format!("protocol mismatch: this install speaks {PROTOCOL_VERSION}"),
        ));
    }
    if frame.len() != 3
        || !matches!(
            frame.get("type").and_then(Value::as_str),
            Some("hello" | "welcome")
        )
        || !frame.contains_key("body")
    {
        return Err(auth("malformed handshake frame"));
    }
    Ok(frame)
}

// ── one link (link.ts, visitor role) ─────────────────────────────────────

/// A host event `{ as, conn, body }`.
pub(crate) struct LinkEvent {
    pub(crate) as_: String,
    pub(crate) conn: String,
    pub(crate) body: Value,
}

/// One queued plaintext, sealed by the writer in send order.
struct Out {
    plaintext: String,
    /// What it counts against the send-queue cap.
    bytes: usize,
    /// A request's id: skipped when its caller stopped waiting.
    request: Option<String>,
}

type OnClose = Box<dyn FnOnce(usize, u16, String) + Send>;

/// One open sealed link to a host.
pub(crate) struct Link {
    peer_public_key: String,
    out: mpsc::UnboundedSender<Out>,
    /// Bytes queued and not yet taken by the writer, bounded by `cap`.
    queued: AtomicUsize,
    cap: usize,
    max_frame_bytes: usize,
    /// Wakes the writer to send the close frame ahead of the queue.
    shut: tokio::sync::Notify,
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, LinkError>>>>,
    next_id: AtomicU64,
    closed: Mutex<Option<(u16, String)>>,
    /// Runs once, when the link closes (its address, code, reason).
    on_close: Mutex<Option<OnClose>>,
}

impl Link {
    pub(crate) fn is_closed(&self) -> bool {
        lock(&self.closed).is_some()
    }

    /// `request`: send and wait for the result body.
    pub(crate) async fn request(
        &self,
        kind: &str,
        body: Value,
        as_: Option<&str>,
        conn: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, LinkError> {
        if let Some((code, _)) = &*lock(&self.closed) {
            return Err(LinkError::new(
                "link_closed",
                format!("link closed ({code})"),
            ));
        }
        let id = format!("v{}", radix36(self.next_id.fetch_add(1, Ordering::Relaxed)));
        let mut m = json!({ "id": id, "type": kind, "body": body });
        if let Some(a) = as_ {
            m["as"] = a.into();
        }
        if let Some(c) = conn {
            m["conn"] = c.into();
        }
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id.clone(), tx);
        if let Err(e) = self.enqueue(&m, Some(&id)) {
            lock(&self.pending).remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(LinkError::new("link_closed", "link closed")),
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(LinkError::new(
                    "timeout",
                    format!("{kind} got no answer within {} ms", timeout.as_millis()),
                ))
            }
        }
    }

    /// Closes now: waiting requests fail at once, queued frames are
    /// dropped and the writer sends the close frame ahead of them.
    pub(crate) fn close(&self, code: u16, reason: &str) {
        self.finish(code, reason);
        self.shut.notify_one();
    }

    /// `write`: queue one message. `too_large` over the frame cap; a full
    /// send queue closes the link with 4429 (`send queue full`).
    fn enqueue(&self, m: &Value, request: Option<&str>) -> Result<(), LinkError> {
        let plaintext = m.to_string();
        if plaintext.len() > self.max_frame_bytes {
            return Err(LinkError::new(
                "too_large",
                format!(
                    "frame of {} bytes is over the {}-byte cap",
                    plaintext.len(),
                    self.max_frame_bytes
                ),
            ));
        }
        // ponytail: counts the sealed frame's upper bound, not its exact
        // wire length (sealed later, in the writer); a little stricter than
        // Node's cap for tiny frames.
        let bytes = sealed_wire_limit(plaintext.len());
        if self.queued.fetch_add(bytes, Ordering::SeqCst) + bytes > self.cap {
            self.queued.fetch_sub(bytes, Ordering::SeqCst);
            self.close(CLOSE_LIMIT, "send queue full");
            return Err(LinkError::new(
                "link_closed",
                "link closed (send queue full)",
            ));
        }
        let out = Out {
            plaintext,
            bytes,
            request: request.map(str::to_owned),
        };
        if self.is_closed() || self.out.send(out).is_err() {
            self.queued.fetch_sub(bytes, Ordering::SeqCst);
            return Err(LinkError::new("link_closed", "link closed"));
        }
        Ok(())
    }

    /// `finish`: every waiting request fails with `link_closed`.
    fn finish(&self, code: u16, reason: &str) -> bool {
        {
            let mut closed = lock(&self.closed);
            if closed.is_some() {
                return false;
            }
            *closed = Some((code, reason.to_owned()));
        }
        for (_, tx) in lock(&self.pending).drain() {
            let _ = tx.send(Err(LinkError::new(
                "link_closed",
                format!("link closed ({code} {reason})"),
            )));
        }
        tracing::info!(code, reason, "Federation link closed");
        let on_close = lock(&self.on_close).take();
        if let Some(f) = on_close {
            f(std::ptr::from_ref(self) as usize, code, reason.to_owned());
        }
        true
    }

    fn settle(&self, m: &Map<String, Value>) {
        let Some(tx) = m
            .get("re")
            .and_then(Value::as_str)
            .and_then(|re| lock(&self.pending).remove(re))
        else {
            // A late answer to a request that already timed out.
            return;
        };
        let out = if m.get("ok") == Some(&Value::Bool(true)) {
            Ok(m.get("body").cloned().unwrap_or(Value::Null))
        } else {
            let e = m.get("error").cloned().unwrap_or_default();
            let code = e["code"].as_str().unwrap_or("internal").to_owned();
            let message = e["message"]
                .as_str()
                .map_or_else(|| code.clone(), str::to_owned);
            Err(LinkError {
                code,
                message,
                close: None,
            })
        };
        let _ = tx.send(out);
    }
}

fn radix36(mut n: u64) -> String {
    const D: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = vec![];
    loop {
        out.push(D[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Run an open link: the writer (seals in send order, paced to
/// `VISITOR_FRAMES_PER_SECOND`), the reader (results, events, the host's
/// pings) and the heartbeat. `on_event` gets host events; `on_close` runs
/// once when the link closes.
#[allow(clippy::too_many_lines)] // three tasks sharing one link, as link.ts
fn run_link(
    ws: Socket,
    mut send: Sealer,
    mut recv: Sealer,
    opts: &DialOptions,
    on_event: Arc<dyn Fn(LinkEvent) + Send + Sync>,
    on_close: OnClose,
    peer_public_key: String,
) -> Arc<Link> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
    let max = opts.max_frame_bytes;
    let link = Arc::new(Link {
        peer_public_key,
        out: tx,
        queued: AtomicUsize::new(0),
        cap: send_queue_cap(max),
        max_frame_bytes: max,
        shut: tokio::sync::Notify::new(),
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(0),
        closed: Mutex::new(None),
        on_close: Mutex::new(Some(on_close)),
    });
    let (mut sink, mut stream) = ws.split();
    // The writer owns the socket's write half and the send key. Every wait
    // (next frame, pace, socket) gives way to `shut`, so a close goes out
    // at once, ahead of whatever is still queued.
    let writer_link = Arc::clone(&link);
    let writer = tokio::spawn(async move {
        let mut window: VecDeque<Instant> = VecDeque::new();
        loop {
            let item = tokio::select! {
                biased;
                () = writer_link.shut.notified() => break,
                item = rx.recv() => match item {
                    Some(item) => item,
                    None => break,
                },
            };
            writer_link.queued.fetch_sub(item.bytes, Ordering::SeqCst);
            if writer_link.is_closed() {
                break;
            }
            // A request whose caller already timed out is not sent.
            if item
                .request
                .as_ref()
                .is_some_and(|id| !lock(&writer_link.pending).contains_key(id))
            {
                continue;
            }
            let now = Instant::now();
            while window
                .front()
                .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1))
            {
                window.pop_front();
            }
            if window.len() >= VISITOR_FRAMES_PER_SECOND
                && let Some(oldest) = window.front()
            {
                let until = *oldest + Duration::from_secs(1);
                tokio::select! {
                    biased;
                    () = writer_link.shut.notified() => break,
                    () = tokio::time::sleep_until(until.into()) => {}
                }
                window.pop_front();
                if item
                    .request
                    .as_ref()
                    .is_some_and(|id| !lock(&writer_link.pending).contains_key(id))
                {
                    continue;
                }
            }
            window.push_back(Instant::now());
            let wire = match send.seal(item.plaintext.as_bytes()) {
                Ok(w) => w,
                Err(e) => {
                    tracing::warn!(err = e, "Federation seal failed");
                    continue;
                }
            };
            let written = tokio::select! {
                biased;
                () = writer_link.shut.notified() => break,
                r = sink.send(Message::text(wire)) => r,
            };
            if written.is_err() {
                writer_link.finish(1006, "socket write failed");
                break;
            }
        }
        let closed = lock(&writer_link.closed).clone();
        if let Some((code, reason)) = closed {
            let frame = Message::Close(Some(CloseFrame {
                code: CloseCode::from(code),
                reason: close_reason(&reason).into(),
            }));
            // A peer that stopped reading does not hold the close up.
            let _ = tokio::time::timeout(CLOSE_FRAME_WAIT, sink.send(frame)).await;
        }
    });
    let reader_link = Arc::clone(&link);
    tokio::spawn(async move {
        let (code, reason) = loop {
            let raw = match stream.next().await {
                Some(Ok(Message::Text(t))) => t.to_string(),
                Some(Ok(Message::Binary(b))) => String::from_utf8_lossy(&b).into_owned(),
                Some(Ok(Message::Close(c))) => {
                    break c.map_or((1005, String::new()), |c| {
                        (u16::from(c.code), c.reason.to_string())
                    });
                }
                Some(Ok(_)) => continue,
                Some(Err(_)) | None => break (1006, String::new()),
            };
            let plaintext = match recv.open(&raw) {
                Ok(p) => p,
                Err(e) => break (CLOSE_AUTH, e),
            };
            if plaintext.len() > max {
                break (CLOSE_LIMIT, "frame too large".into());
            }
            let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&plaintext) else {
                break (CLOSE_AUTH, "malformed message".into());
            };
            match m.get("type").and_then(Value::as_str) {
                Some("result") => reader_link.settle(&m),
                Some("event") => {
                    let (Some(as_), Some(conn)) = (
                        m.get("as").and_then(Value::as_str),
                        m.get("conn").and_then(Value::as_str),
                    ) else {
                        break (CLOSE_AUTH, "malformed message".into());
                    };
                    on_event(LinkEvent {
                        as_: as_.to_owned(),
                        conn: conn.to_owned(),
                        body: m.get("body").cloned().unwrap_or(Value::Null),
                    });
                }
                Some(kind) => {
                    // `answerHost`: only the heartbeat.
                    let re = m.get("id").cloned().unwrap_or_default();
                    let id = format!(
                        "v{}",
                        radix36(reader_link.next_id.fetch_add(1, Ordering::Relaxed))
                    );
                    let reply = if kind == "ping" {
                        json!({ "id": id, "type": "result", "re": re, "ok": true, "body": {} })
                    } else {
                        json!({ "id": id, "type": "result", "re": re, "ok": false,
                                "error": { "code": "unsupported", "message": format!("unsupported request type {kind}") } })
                    };
                    if let Err(e) = reader_link.enqueue(&reply, None) {
                        tracing::debug!(err = e.message, "Federation heartbeat answer not queued");
                    }
                }
                None => break (CLOSE_AUTH, "malformed message".into()),
            }
        };
        // The socket closed under us (`handleSocketClose`), or we refused a
        // frame: the link is done, and the writer closes the socket.
        reader_link.close(code, &reason);
        drop(writer);
    });
    // The heartbeat: a ping every `heartbeatSeconds`, three missed closes.
    let beat = Arc::downgrade(&link);
    let every = opts.heartbeat;
    tokio::spawn(async move {
        let mut missed = 0;
        loop {
            tokio::time::sleep(every).await;
            let Some(link) = beat.upgrade().filter(|l| !l.is_closed()) else {
                return;
            };
            match link.request("ping", json!({}), None, None, every).await {
                Ok(_) => missed = 0,
                Err(e) if e.code == "timeout" => {
                    missed += 1;
                    if missed >= MAX_MISSED_PINGS {
                        link.close(CLOSE_NORMAL, "heartbeat timeout");
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });
    link
}

// ── the pool (visitor-client.ts) ─────────────────────────────────────────

/// Link up or down, per host.
pub(crate) type StateListener = Arc<dyn Fn(&str, bool) + Send + Sync>;
pub(crate) type EventListener = Arc<dyn Fn(&str, LinkEvent) + Send + Sync>;

#[derive(Default)]
struct Entry {
    url: String,
    good_url: Option<String>,
    link: Option<Arc<Link>>,
    retainers: usize,
    attempt: u32,
    retry: Option<tokio::task::JoinHandle<()>>,
    up_since: Option<Instant>,
    refused: bool,
    halted: bool,
}

/// What the pool reads per dial: whether visiting is on, the identity and
/// the dial options.
pub(crate) trait PoolHost: Send + Sync {
    fn visits(&self) -> futures_util::future::BoxFuture<'_, bool>;
    fn identity(&self) -> futures_util::future::BoxFuture<'_, Result<Arc<Identity>, String>>;
    fn options(&self) -> futures_util::future::BoxFuture<'_, DialOptions>;
}

/// One link per host install, shared by every user here.
pub(crate) struct Pool {
    me: Weak<Pool>,
    host: Box<dyn PoolHost>,
    entries: Mutex<HashMap<String, Entry>>,
    /// Serialises dials per host (`connecting`).
    dialing: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    on_state: StateListener,
    on_event: EventListener,
    generation: AtomicU64,
}

impl Pool {
    pub(crate) fn new(
        host: Box<dyn PoolHost>,
        on_state: StateListener,
        on_event: EventListener,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            host,
            entries: Mutex::new(HashMap::new()),
            dialing: Mutex::new(HashMap::new()),
            on_state,
            on_event,
            generation: AtomicU64::new(0),
        })
    }

    /// `state(host)`: whether its link is open.
    pub(crate) fn is_up(&self, host: &str) -> bool {
        lock(&self.entries)
            .get(host)
            .and_then(|e| e.link.as_ref())
            .is_some_and(|l| !l.is_closed())
    }

    #[cfg(test)]
    pub(crate) fn retainers(&self, host: &str) -> usize {
        lock(&self.entries).get(host).map_or(0, |e| e.retainers)
    }

    fn entry_url(&self, host: &str, url: &str) {
        let mut entries = lock(&self.entries);
        let e = entries.entry(host.to_owned()).or_default();
        if !url.is_empty() && e.good_url.is_none() {
            url.clone_into(&mut e.url);
        }
    }

    /// `request`: the open link to `host` (dialled when there is none),
    /// then the request.
    pub(crate) async fn request(
        &self,
        host: &str,
        url: &str,
        kind: &str,
        body: Value,
        as_: &str,
        conn: &str,
    ) -> Result<Value, LinkError> {
        self.request_link(host, url)
            .await?
            .request(kind, body, Some(as_), Some(conn), REQUEST_TIMEOUT)
            .await
    }

    pub(crate) async fn request_without_connection(
        &self,
        host: &str,
        url: &str,
        kind: &str,
        body: Value,
        as_: &str,
    ) -> Result<Value, LinkError> {
        self.request_link(host, url)
            .await?
            .request(kind, body, Some(as_), None, REQUEST_TIMEOUT)
            .await
    }

    pub(super) async fn instance_identity(&self) -> Result<Arc<Identity>, String> {
        self.host.identity().await
    }

    pub(super) async fn join_space(
        &self,
        host: &str,
        url: &str,
        token: &str,
        user: &str,
        username: &str,
    ) -> Result<(Value, String), LinkError> {
        let identity = self
            .host
            .identity()
            .await
            .map_err(|err| LinkError::new("internal", err))?;
        let seed = identity.sign(b"octipus/federation/member-ref/v1");
        let digest = digest::digest(&digest::SHA256, &seed);
        let key = hmac::Key::new(hmac::HMAC_SHA256, digest.as_ref());
        let signed = hmac::sign(&key, format!("{host}\n{user}").as_bytes());
        let reference = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signed.as_ref());
        let name = String::from_utf16_lossy(&username.encode_utf16().take(40).collect::<Vec<_>>());
        let link = self.request_link(host, url).await?;
        let answer = link
            .request(
                "space.join",
                json!({"token":token,"user":{"ref":reference,"name":name}}),
                None,
                None,
                REQUEST_TIMEOUT,
            )
            .await?;
        Ok((answer, link.peer_public_key.clone()))
    }

    async fn request_link(&self, host: &str, url: &str) -> Result<Arc<Link>, LinkError> {
        self.entry_url(host, url);
        {
            let mut entries = lock(&self.entries);
            if let Some(e) = entries.get_mut(host) {
                e.refused = false;
                e.halted = false;
            }
        }
        let candidate = (!url.is_empty()).then_some(url);
        self.connect(host, candidate).await
    }

    /// `retain`: keep the link up, redialling with backoff, until released.
    pub(crate) fn retain(&self, host: &str, url: &str) -> impl FnOnce() + Send + 'static {
        self.entry_url(host, url);
        let dial = {
            let mut entries = lock(&self.entries);
            let e = entries.entry(host.to_owned()).or_default();
            e.retainers += 1;
            e.refused = false;
            e.halted = false;
            e.link.as_ref().is_none_or(|l| l.is_closed())
        };
        if dial {
            self.schedule_redial(host, 0, true);
        }
        let me = self.me.clone();
        let host = host.to_owned();
        move || {
            if let Some(pool) = me.upgrade() {
                let mut entries = lock(&pool.entries);
                if let Some(e) = entries.get_mut(&host) {
                    e.retainers = e.retainers.saturating_sub(1);
                    if e.retainers == 0
                        && let Some(r) = e.retry.take()
                    {
                        r.abort();
                    }
                }
            }
        }
    }

    /// `closeAll`: visiting went off. Retainers stay counted.
    pub(crate) fn close_all(&self, code: u16, reason: &str) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let links: Vec<Arc<Link>> = {
            let mut entries = lock(&self.entries);
            entries
                .values_mut()
                .filter_map(|e| {
                    e.halted = true;
                    if let Some(r) = e.retry.take() {
                        r.abort();
                    }
                    e.link.clone()
                })
                .collect()
        };
        for l in links {
            l.close(code, reason);
        }
    }

    /// `resume`: visiting came back on; redial every retained host.
    pub(crate) fn resume(&self) {
        let hosts: Vec<String> = {
            let mut entries = lock(&self.entries);
            entries
                .iter_mut()
                .filter_map(|(h, e)| {
                    e.halted = false;
                    (e.retainers > 0 && e.link.as_ref().is_none_or(|l| l.is_closed()))
                        .then(|| h.clone())
                })
                .collect()
        };
        for h in hosts {
            self.schedule_redial(&h, 0, true);
        }
    }

    async fn connect(&self, host: &str, candidate: Option<&str>) -> Result<Arc<Link>, LinkError> {
        if !self.host.visits().await {
            return Err(LinkError::new(
                "federation_off",
                "This install does not visit spaces on other installs (federation.mode)",
            ));
        }
        let gate = Arc::clone(lock(&self.dialing).entry(host.to_owned()).or_default());
        let _turn = gate.lock().await;
        let (url, good) = {
            let entries = lock(&self.entries);
            let e = entries.get(host);
            if let Some(l) = e.and_then(|e| e.link.clone()).filter(|l| !l.is_closed()) {
                return Ok(l);
            }
            (
                e.map(|e| e.url.clone()).unwrap_or_default(),
                e.and_then(|e| e.good_url.clone()),
            )
        };
        // Another address than the known good one is tried on its own.
        let url = match (candidate, &good) {
            (Some(c), Some(g)) if c != g => c.to_owned(),
            _ => url,
        };
        self.dial(host, &url).await
    }

    async fn dial(&self, host: &str, url: &str) -> Result<Arc<Link>, LinkError> {
        if url.is_empty() {
            return Err(LinkError::new(
                "unknown_host",
                format!("No address known for {host}"),
            ));
        }
        let generation = self.generation.load(Ordering::SeqCst);
        let identity = self
            .host
            .identity()
            .await
            .map_err(|e| LinkError::new("internal", e))?;
        let opts = self.host.options().await;
        let (ws, recv, send, peer_public_key) = match dial_peer(url, host, &identity, &opts).await {
            Ok(x) => x,
            Err(err) => {
                let good = lock(&self.entries)
                    .get(host)
                    .and_then(|e| e.good_url.clone());
                if matches!(err.close, Some(CLOSE_FORBIDDEN | CLOSE_PROTOCOL))
                    && good.as_deref().is_none_or(|g| g == url)
                    && let Some(e) = lock(&self.entries).get_mut(host)
                {
                    e.refused = true;
                    tracing::warn!(
                        host,
                        "Federation host refused the link: not redialling until asked again"
                    );
                }
                return Err(err);
            }
        };
        let me = self.me.clone();
        let events = Arc::clone(&self.on_event);
        let event_host = host.to_owned();
        let on_event: Arc<dyn Fn(LinkEvent) + Send + Sync> =
            Arc::new(move |e| events(&event_host, e));
        let closed_host = host.to_owned();
        let on_close: OnClose = Box::new(move |addr, code, reason| {
            if let Some(pool) = me.upgrade() {
                pool.link_closed(&closed_host, addr, code, &reason);
            }
        });
        let link = run_link(ws, send, recv, &opts, on_event, on_close, peer_public_key);
        if generation != self.generation.load(Ordering::SeqCst) || !self.host.visits().await {
            link.close(CLOSE_NORMAL, "no longer wanted");
            return Err(LinkError::new(
                "federation_off",
                "Visiting was turned off while the link was opening",
            ));
        }
        {
            let mut entries = lock(&self.entries);
            let e = entries.entry(host.to_owned()).or_default();
            e.good_url = Some(url.to_owned());
            url.clone_into(&mut e.url);
            e.link = Some(Arc::clone(&link));
            e.up_since = Some(Instant::now());
        }
        (self.on_state)(host, true);
        tracing::info!(host, "Federation outbound link up");
        Ok(link)
    }

    /// `linkClosed`: `closed` is the closed link's address.
    fn link_closed(&self, host: &str, closed: usize, code: u16, reason: &str) {
        let redial = {
            let mut entries = lock(&self.entries);
            let Some(e) = entries.get_mut(host) else {
                return;
            };
            if e.link
                .as_ref()
                .is_none_or(|l| Arc::as_ptr(l) as usize != closed)
            {
                return;
            }
            e.link = None;
            if e.halted {
                None
            } else if matches!(code, CLOSE_FORBIDDEN | CLOSE_PROTOCOL) {
                e.refused = true;
                None
            } else {
                e.attempt = if e.up_since.is_some_and(|t| t.elapsed() >= STABLE_LINK) {
                    0
                } else {
                    e.attempt + 1
                };
                (e.retainers > 0).then_some(e.attempt)
            }
        };
        (self.on_state)(host, false);
        tracing::info!(host, code, reason, "Federation outbound link down");
        if let Some(attempt) = redial {
            self.schedule_redial(host, attempt, false);
        }
    }

    /// Dial again after the backoff for `attempt` (now for a first retain).
    fn schedule_redial(&self, host: &str, attempt: u32, now: bool) {
        let mut entries = lock(&self.entries);
        let Some(e) = entries.get_mut(host) else {
            return;
        };
        if e.retry.as_ref().is_some_and(|r| !r.is_finished())
            || e.retainers == 0
            || e.refused
            || e.halted
        {
            return;
        }
        let delay = if now {
            Duration::ZERO
        } else {
            reconnect_delay(attempt)
        };
        let me = self.me.clone();
        let host = host.to_owned();
        e.retry = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(pool) = me.upgrade() else {
                return;
            };
            {
                let mut entries = lock(&pool.entries);
                let Some(e) = entries.get_mut(&host) else {
                    return;
                };
                e.retry = None;
                if e.retainers == 0
                    || e.refused
                    || e.halted
                    || e.link.as_ref().is_some_and(|l| !l.is_closed())
                {
                    return;
                }
            }
            if !pool.host.visits().await {
                return;
            }
            if let Err(err) = pool.connect(&host, None).await {
                let again = {
                    let mut entries = lock(&pool.entries);
                    entries
                        .get_mut(&host)
                        .filter(|e| !e.refused && !e.halted)
                        .map(|e| {
                            e.attempt = attempt + 1;
                            e.attempt
                        })
                };
                if let Some(next) = again {
                    tracing::warn!(
                        host,
                        attempt = next,
                        err = err.message,
                        "Federation redial failed"
                    );
                    pool.schedule_redial(&host, next, false);
                }
            }
        }));
    }
}

/// `reconnectDelay`: exponential from 1 s, capped at 60 s, upper half
/// jittered.
fn reconnect_delay(attempt: u32) -> Duration {
    let ceiling = RECONNECT_MAX_MS
        .min(RECONNECT_BASE_MS * 2f64.powi(i32::try_from(attempt.min(30)).unwrap_or(30)));
    let mut b = [0u8; 2];
    let _ = SystemRandom::new().fill(&mut b);
    let rand = f64::from(u16::from_be_bytes(b)) / f64::from(u16::MAX);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Duration::from_millis((ceiling / 2.0 + rand * ceiling / 2.0).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_and_instance_id_match_node() {
        // Node: base32 of [0xff, 0x00] is "74aa"; of "f" is "my".
        assert_eq!(base32(&[0xff, 0x00]), "74aa");
        assert_eq!(base32(b"f"), "my");
        assert_eq!(instance_id_of(b"x").len(), INSTANCE_ID_LENGTH);
    }

    #[test]
    fn seal_round_trips_and_refuses_replay() {
        let key = [7u8; 32];
        let mut a = Sealer::new(&key, "visitor").unwrap();
        let mut b = Sealer::new(&key, "visitor").unwrap();
        let w0 = a.seal(b"hello").unwrap();
        let w1 = a.seal(b"again").unwrap();
        assert_eq!(b.open(&w0).unwrap(), b"hello");
        assert!(b.open(&w0).is_err(), "a replayed frame fails");
        assert_eq!(b.open(&w1).unwrap(), b"again");
        // Another direction's label does not open it.
        let mut c = Sealer::new(&key, "host").unwrap();
        assert!(
            c.open(&Sealer::new(&key, "visitor").unwrap().seal(b"x").unwrap())
                .is_err()
        );
    }

    #[test]
    fn rejected_sealed_frames_preserve_the_expected_sequence() {
        let key = [7u8; 32];
        let mut sender = Sealer::new(&key, "visitor").unwrap();
        let first = sender.seal(b"").unwrap();
        let second = sender.seal(b"next").unwrap();
        let parsed: Value = serde_json::from_str(&first).unwrap();
        let mut receiver = Sealer::new(&key, "visitor").unwrap();
        for invalid in [
            "{".to_owned(),
            "null".to_owned(),
            "[]".to_owned(),
            json!({"v": PROTOCOL_VERSION, "s": 0, "c": "!"}).to_string(),
            json!({"v": PROTOCOL_VERSION, "s": 0, "c": B64.encode([0u8; 15])}).to_string(),
            json!({"v": PROTOCOL_VERSION, "s": 0, "c": B64.encode([0u8; 16])}).to_string(),
            json!({"v": PROTOCOL_VERSION, "s": -1, "c": parsed["c"]}).to_string(),
            json!({"v": PROTOCOL_VERSION + 1, "s": 0, "c": parsed["c"]}).to_string(),
            json!({"v": PROTOCOL_VERSION, "s": 0, "c": parsed["c"], "extra": true}).to_string(),
            second.clone(),
        ] {
            assert!(receiver.open(&invalid).is_err(), "{invalid}");
            assert_eq!(receiver.seq, 0);
        }
        assert_eq!(receiver.open(&first).unwrap(), b"");
        assert_eq!(receiver.open(&second).unwrap(), b"next");
    }

    #[tokio::test]
    async fn literal_peer_targets_obey_transport_and_lan_boundaries() {
        // Literal addresses keep this test independent of DNS and network access.
        for raw in [
            "not a URL",
            "https://127.0.0.1/",
            "ws://user:password@127.0.0.1/",
            "ws://127.0.0.1/",
            "wss://127.0.0.1/",
            "wss://[::1]/",
            "ws://8.8.8.8/",
        ] {
            assert!(vet(raw, &[]).await.is_err(), "{raw}");
        }
        for (raw, lan, expected) in [
            (
                "ws://127.0.0.1:4321/remote/link",
                "127.0.0.1/32",
                "127.0.0.1:4321",
            ),
            ("wss://127.0.0.1/remote/link", "127.0.0.1", "127.0.0.1:443"),
            ("ws://[::1]/remote/link", "::1/128", "[::1]:80"),
        ] {
            let (url, address) = vet(raw, &[lan.into()]).await.unwrap();
            assert_eq!(address.to_string(), expected);
            assert_eq!(url.path(), "/remote/link");
        }
        assert!(
            vet("ws://127.0.0.2/", &["127.0.0.1/32".into()])
                .await
                .is_err()
        );
    }

    #[test]
    fn identity_signs_and_verifies() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            B64.encode(pkcs8.as_ref())
        );
        let id = Identity::from_pem(&pem).unwrap();
        assert_eq!(id.instance_id.len(), INSTANCE_ID_LENGTH);
        let sig = id.sign(b"t");
        assert!(verify_ed25519(&id.public_spki_b64, b"t", &sig));
        assert!(!verify_ed25519(&id.public_spki_b64, b"u", &sig));
    }

    #[test]
    fn transcript_is_length_prefixed() {
        assert_eq!(
            transcript(&["ab".into(), String::new()]),
            b"\0\0\0\x02ab\0\0\0\0"
        );
    }

    #[test]
    fn lan_matches_cidrs_and_addresses() {
        let lan = vec!["127.0.0.1/32".to_owned(), "10.0.0.5".to_owned()];
        assert!(in_lan(&lan, "127.0.0.1".parse().unwrap()));
        assert!(in_lan(&lan, "10.0.0.5".parse().unwrap()));
        assert!(!in_lan(&lan, "10.0.0.6".parse().unwrap()));
    }

    /// A link over loopback to a peer that either reads (counting sealed
    /// frames, then reporting the close code it got) or never reads.
    async fn test_link(
        reads: bool,
        max_frame_bytes: usize,
    ) -> (
        Arc<Link>,
        oneshot::Receiver<(u16, String)>,
        Arc<AtomicUsize>,
        oneshot::Receiver<Option<u16>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let frames = Arc::new(AtomicUsize::new(0));
        let (peer_tx, peer_rx) = oneshot::channel();
        let counted = Arc::clone(&frames);
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            if !reads {
                // Holds the socket open without reading a byte.
                tokio::time::sleep(Duration::from_mins(1)).await;
                return;
            }
            let mut code = None;
            while let Some(Ok(m)) = ws.next().await {
                match m {
                    Message::Text(_) => {
                        counted.fetch_add(1, Ordering::SeqCst);
                    }
                    Message::Close(c) => {
                        code = c.map(|c| u16::from(c.code));
                        break;
                    }
                    _ => {}
                }
            }
            let _ = peer_tx.send(code);
        });
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (ws, _) = tokio_tungstenite::client_async(
            format!("ws://{addr}/"),
            tokio_tungstenite::MaybeTlsStream::Plain(tcp),
        )
        .await
        .unwrap();
        let (close_tx, close_rx) = oneshot::channel();
        let opts = DialOptions {
            lan: vec![],
            max_frame_bytes,
            heartbeat: Duration::from_hours(1),
        };
        let link = run_link(
            ws,
            Sealer::new(&[1; 32], "visitor").unwrap(),
            Sealer::new(&[2; 32], "host").unwrap(),
            &opts,
            Arc::new(|_| {}),
            Box::new(move |_, code, reason| {
                let _ = close_tx.send((code, reason));
            }),
            String::new(),
        );
        (link, close_rx, frames, peer_rx)
    }

    #[tokio::test]
    async fn full_send_queue_closes_the_link_with_4429() {
        let (link, closed, _, _) = test_link(false, 64 * 1024).await;
        let body = json!({ "pad": "x".repeat(60_000) });
        let mut waiting = vec![];
        // 4 MiB / ~80 KiB sealed: the queue fills within ~60 frames, while
        // the pace lets only 40 a second out.
        for _ in 0..200 {
            let (l, b) = (Arc::clone(&link), body.clone());
            waiting.push(tokio::spawn(async move {
                l.request("ping", b, None, None, Duration::from_secs(30))
                    .await
            }));
        }
        let (code, reason) = tokio::time::timeout(Duration::from_secs(5), closed)
            .await
            .expect("link closes promptly")
            .unwrap();
        assert_eq!((code, reason.as_str()), (CLOSE_LIMIT, "send queue full"));
        for w in waiting {
            let err = tokio::time::timeout(Duration::from_secs(2), w)
                .await
                .expect("waiting requests fail at once")
                .unwrap()
                .unwrap_err();
            assert_eq!(err.code, "link_closed");
        }
        assert!(link.queued.load(Ordering::SeqCst) <= link.cap);
    }

    #[tokio::test]
    async fn close_goes_out_ahead_of_the_paced_queue() {
        let (link, _, frames, peer) = test_link(true, 64 * 1024).await;
        // 200 frames at 40 a second is five seconds of backlog.
        for _ in 0..200 {
            let l = Arc::clone(&link);
            tokio::spawn(async move {
                let _ = l
                    .request("ping", json!({}), None, None, Duration::from_secs(30))
                    .await;
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        link.close(CLOSE_NORMAL, "bye");
        let code = tokio::time::timeout(Duration::from_secs(1), peer)
            .await
            .expect("close frame within a second")
            .unwrap();
        assert_eq!(code, Some(CLOSE_NORMAL));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(frames.load(Ordering::SeqCst) <= VISITOR_FRAMES_PER_SECOND + 1);
        let err = link
            .request("ping", json!({}), None, None, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err.code, "link_closed");
    }

    #[tokio::test]
    async fn requests_that_timed_out_in_the_queue_are_not_sent() {
        let (link, _, frames, _) = test_link(true, 64 * 1024).await;
        // The first second's budget goes out at once ...
        for _ in 0..VISITOR_FRAMES_PER_SECOND {
            let l = Arc::clone(&link);
            tokio::spawn(async move {
                let _ = l
                    .request("ping", json!({}), None, None, Duration::from_secs(30))
                    .await;
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        // ... these wait for the next second and time out first.
        let expired: Vec<_> = (0..20)
            .map(|_| link.request("ping", json!({}), None, None, Duration::from_millis(20)))
            .collect();
        for r in futures_util::future::join_all(expired).await {
            assert_eq!(r.unwrap_err().code, "timeout");
        }
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        assert_eq!(frames.load(Ordering::SeqCst), VISITOR_FRAMES_PER_SECOND);
        link.close(CLOSE_NORMAL, "done");
    }

    #[tokio::test]
    async fn frames_over_the_cap_fail_without_queueing() {
        let (link, _, _, _) = test_link(true, 1024).await;
        let err = link
            .request(
                "ping",
                json!({ "pad": "x".repeat(2048) }),
                None,
                None,
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "too_large");
        assert_eq!(link.queued.load(Ordering::SeqCst), 0);
        assert!(!link.is_closed());
        link.close(CLOSE_NORMAL, "done");
    }
}
