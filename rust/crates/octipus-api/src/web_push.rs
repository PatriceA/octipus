//! Web Push to installed web apps (PWA): RFC 8291 `aes128gcm` message
//! encryption and RFC 8292 VAPID, with `ring` only. A `push_tokens` row of
//! platform `web` holds the browser's `PushSubscription` JSON. The instance
//! posts straight to the browser vendor's push service; the payload is
//! end-to-end encrypted to the browser, so no relay is involved.
//!
//! The VAPID key pair is made on first need and kept in the system vault as
//! the reserved secret [`VAULT_NAME`] (no agent or route reads it).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use ring::{aead, agreement, hkdf};
use serde_json::{Map, Value, json};

use crate::pipeline::Native;

pub(crate) const VAULT_NAME: &str = "web_push_vapid";
/// Push services browsers use; nothing else is ever posted to (a token is
/// user input, so an open endpoint would be a server-side request forgery).
const PUSH_HOSTS: [&str; 3] = [
    "fcm.googleapis.com",
    "android.googleapis.com",
    "updates.push.services.mozilla.com",
];
/// Push services whose hosts vary below one domain.
const PUSH_DOMAINS: [&str; 2] = [".push.apple.com", ".notify.windows.com"];
/// The serialized payload must fit one 4096-octet record (minus the 86-octet
/// header, padding delimiter and tag); kept well below that.
const MAX_PLAINTEXT: usize = 3800;
const TTL_SECS: u32 = 86_400;

fn b64(raw: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(raw.trim_end_matches('=')).ok()
}

/// A browser subscription: endpoint, `p256dh` (65 octets), `auth` (16).
pub(crate) struct Subscription {
    endpoint: url::Url,
    p256dh: Vec<u8>,
    auth: Vec<u8>,
}

/// `PushSubscription.toJSON()` as stored, `None` unless an https endpoint of
/// a known push service with well-formed keys.
pub(crate) fn parse(token: &str) -> Option<Subscription> {
    let v: Value = serde_json::from_str(token).ok()?;
    let endpoint = url::Url::parse(v["endpoint"].as_str()?).ok()?;
    let host = endpoint.host_str()?;
    if endpoint.scheme() != "https"
        || !(PUSH_HOSTS.contains(&host) || PUSH_DOMAINS.iter().any(|d| host.ends_with(d)))
    {
        return None;
    }
    let p256dh = b64(v["keys"]["p256dh"].as_str()?).filter(|k| k.len() == 65)?;
    let auth = b64(v["keys"]["auth"].as_str()?).filter(|k| k.len() == 16)?;
    Some(Subscription {
        endpoint,
        p256dh,
        auth,
    })
}

struct Len(usize);
impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand(prk: &hkdf::Prk, info: &[&[u8]], len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    #[allow(clippy::expect_used)] // lengths are far below 255 * 32
    prk.expand(info, Len(len))
        .and_then(|okm| okm.fill(&mut out))
        .expect("HKDF length");
    out
}

/// RFC 8291 §3.4 and RFC 8188 with one record: the `aes128gcm` body for a
/// shared ECDH secret, given as the ECDH step itself is ring's (and ring
/// takes no fixed ephemeral key, which the test vector needs).
fn encrypt(
    ecdh: &[u8],
    as_public: &[u8],
    sub: &Subscription,
    salt: &[u8; 16],
    plaintext: &[u8],
) -> Vec<u8> {
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, &sub.auth).extract(ecdh);
    let ikm = expand(&prk_key, &[b"WebPush: info\0", &sub.p256dh, as_public], 32);
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let cek = expand(&prk, &[b"Content-Encoding: aes128gcm\0"], 16);
    let nonce = expand(&prk, &[b"Content-Encoding: nonce\0"], 12);
    let mut record = [plaintext, &[2]].concat();
    #[allow(clippy::expect_used)] // fixed 16-octet key and 12-octet nonce
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).expect("CEK"))
        .seal_in_place_append_tag(
            aead::Nonce::try_assume_unique_for_key(&nonce).expect("nonce"),
            aead::Aad::empty(),
            &mut record,
        )
        .expect("AES-GCM seal");
    #[allow(clippy::cast_possible_truncation)] // 65
    let id_len = as_public.len() as u8;
    [
        salt.as_slice(),
        &4096u32.to_be_bytes(),
        &[id_len],
        as_public,
        &record,
    ]
    .concat()
}

/// RFC 8292 `Authorization` value for `endpoint`.
fn vapid(key: &EcdsaKeyPair, endpoint: &url::Url, sub: &str, now: u64) -> Option<String> {
    let header = URL_SAFE_NO_PAD.encode(r#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = URL_SAFE_NO_PAD.encode(
        json!({ "aud": endpoint.origin().ascii_serialization(), "exp": now + 12 * 3600, "sub": sub })
            .to_string(),
    );
    let input = format!("{header}.{claims}");
    let sig = key.sign(&SystemRandom::new(), input.as_bytes()).ok()?;
    Some(format!(
        "vapid t={input}.{}, k={}",
        URL_SAFE_NO_PAD.encode(sig.as_ref()),
        URL_SAFE_NO_PAD.encode(key.public_key().as_ref())
    ))
}

static KEY: tokio::sync::Mutex<Option<Arc<EcdsaKeyPair>>> = tokio::sync::Mutex::const_new(None);

/// The VAPID key pair, generated into the system vault on first need.
// ponytail: the lock is per process; two processes making the key at the same first moment would race. A pg advisory lock if that ever matters.
pub(crate) async fn key(native: &Native) -> Result<Arc<EcdsaKeyPair>, String> {
    let mut cached = KEY.lock().await;
    if let Some(k) = cached.as_ref() {
        return Ok(Arc::clone(k));
    }
    let rng = SystemRandom::new();
    let keys = native.vault_keys().await.map_err(|e| e.to_string())?;
    let stored = crate::routes::vault::install_secret(&native.db, &keys, VAULT_NAME)
        .await
        .map_err(|e| e.to_string())?;
    let pkcs8 = if let Some(raw) = stored.as_deref() {
        // Never replace an unreadable key: every subscription depends on it.
        b64(raw).ok_or("stored VAPID key unreadable")?
    } else {
        let p = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| "VAPID key generation failed")?;
        crate::routes::settings::set_system_secret(
            &native.db,
            &keys,
            VAULT_NAME,
            &URL_SAFE_NO_PAD.encode(p.as_ref()),
            "Web Push VAPID key (docs/RELAY.md)",
            &["system"],
        )
        .await
        .map_err(|e| e.to_string())??;
        p.as_ref().to_vec()
    };
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
        .map_err(|_| "stored VAPID key unreadable")?;
    let pair = Arc::new(pair);
    *cached = Some(Arc::clone(&pair));
    Ok(pair)
}

/// The public key browsers pass as `applicationServerKey` (base64url).
pub(crate) async fn public_key(native: &Native) -> Result<String, String> {
    Ok(URL_SAFE_NO_PAD.encode(key(native).await?.public_key().as_ref()))
}

/// The VAPID contact: the instance's https public address, else a generic one.
async fn contact(native: &Native) -> String {
    let snap = native.settings().current().await;
    let url = snap
        .as_deref()
        .map(|s| crate::pipeline::public_url(native.settings().env(), s).to_owned())
        .unwrap_or_default();
    // ponytail: no setting for a contact address; add `notifications.webPushContact` when a push service asks for one.
    if url.starts_with("https://") {
        url.trim_end_matches('/').to_owned()
    } else {
        "mailto:webpush@example.com".to_owned()
    }
}

/// What the service worker shows (web/public/sw.js): title, body, the page
/// to open and a tag that collapses repeats of one chat or request.
fn payload(title: &str, body: &str, data: &Map<String, Value>) -> Vec<u8> {
    let session = data.get("sessionId").and_then(Value::as_str);
    // `sessionHref` (web/lib/workspace-links.ts): an empty workspace makes the
    // app ask the server which one the chat is in.
    let url = session.map_or_else(
        || "/".to_owned(),
        |s| {
            let ws = data
                .get("workspaceId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let q = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("session", s)
                .append_pair("workspace", ws)
                .finish();
            format!("/chat?{q}")
        },
    );
    let tag = data.get("requestId").and_then(Value::as_str).or(session);
    let title = prefix(title, 200);
    let mut data = Some(data);
    let ser = |body: &str, data: Option<&Map<String, Value>>| {
        json!({ "title": title, "body": body, "url": url, "tag": tag, "data": data }).to_string()
    };
    if ser("", data).len() > MAX_PLAINTEXT {
        // ponytail: only an oversized `data` gets here; the page link survives.
        data = None;
    }
    // Escaping grows a byte up to six-fold: the longest body prefix whose
    // serialized form fits, by bisection.
    let (mut lo, mut hi) = (0, body.len() + 1);
    while hi - lo > 1 {
        let mid = usize::midpoint(lo, hi);
        if ser(prefix(body, mid), data).len() <= MAX_PLAINTEXT {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    ser(prefix(body, lo), data).into_bytes()
}

/// The longest prefix of `s` of at most `max` bytes on a char boundary.
fn prefix(s: &str, max: usize) -> &str {
    let mut cut = s.len().min(max);
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

/// The web half of `devices::send_to_user`: one POST per subscription.
/// Returns the accepted count and the tokens the push service called gone
/// (401/403/404/410, or no longer a valid subscription). Never logs tokens or text.
pub(crate) async fn send(
    native: &Native,
    tokens: &[String],
    title: &str,
    body: &str,
    data: &Map<String, Value>,
) -> (usize, Vec<String>) {
    let (mut accepted, mut dead) = (0, Vec::new());
    let key = match key(native).await {
        Ok(k) => k,
        Err(err) => {
            tracing::warn!(err, "web push: no VAPID key");
            return (0, dead);
        }
    };
    let Ok(http) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return (0, dead);
    };
    let sub_claim = contact(native).await;
    let urgency = if data.get("kind").and_then(Value::as_str) == Some("approval") {
        "high"
    } else {
        "normal"
    };
    let plaintext = payload(title, body, data);
    let rng = SystemRandom::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for token in tokens {
        let Some(sub) = parse(token) else {
            dead.push(token.clone());
            continue;
        };
        let mut salt = [0u8; 16];
        let Ok(eph) = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng) else {
            continue;
        };
        let (Ok(as_public), Ok(())) = (eph.compute_public_key(), rng.fill(&mut salt)) else {
            continue;
        };
        let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &sub.p256dh);
        let Ok(body) = agreement::agree_ephemeral(eph, &peer, |ecdh| {
            encrypt(ecdh, as_public.as_ref(), &sub, &salt, &plaintext)
        }) else {
            dead.push(token.clone());
            continue;
        };
        let Some(auth) = vapid(&key, &sub.endpoint, &sub_claim, now) else {
            continue;
        };
        let res = http
            .post(sub.endpoint.clone())
            .header("authorization", auth)
            .header("content-encoding", "aes128gcm")
            .header("content-type", "application/octet-stream")
            .header("ttl", TTL_SECS.to_string())
            .header("urgency", urgency)
            .body(body)
            .send()
            .await;
        match res.map(|r| r.status().as_u16()) {
            Ok(200..=299) => accepted += 1,
            // 401/403: the subscription was made with another VAPID key.
            Ok(401 | 403 | 404 | 410) => dead.push(token.clone()),
            Ok(status) => tracing::warn!(status, "web push rejected"),
            Err(err) => tracing::warn!(err = %err.without_url(), "web push failed"),
        }
    }
    (accepted, dead)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn d(s: &str) -> Vec<u8> {
        b64(&s.replace([' ', '\n'], "")).unwrap()
    }

    /// RFC 8291 Appendix A: fixed ECDH secret, salt and keys give the exact
    /// message of RFC 8291 §5.
    #[test]
    fn rfc8291_appendix_a() {
        let token = json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/x",
            "keys": {
                "p256dh": "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
                "auth": "BTBZMqHH6r4Tts7J_aSIgg",
            }
        })
        .to_string();
        let sub = parse(&token).unwrap();
        let salt: [u8; 16] = d("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let out = encrypt(
            &d("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs"),
            &d(
                "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
            ),
            &sub,
            &salt,
            b"When I grow up, I want to be a watermelon",
        );
        assert_eq!(
            URL_SAFE_NO_PAD.encode(out),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn vapid_jwt_verifies_with_the_public_key() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let ep = url::Url::parse("https://updates.push.services.mozilla.com/wpush/v2/abc").unwrap();
        let auth = vapid(&key, &ep, "mailto:webpush@example.com", 1_000).unwrap();
        let (t, k) = auth
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        let (input, sig) = t.rsplit_once('.').unwrap();
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, d(k))
            .verify(input.as_bytes(), &d(sig))
            .unwrap();
        let claims: Value = serde_json::from_slice(&d(input.split('.').nth(1).unwrap())).unwrap();
        assert_eq!(claims["aud"], "https://updates.push.services.mozilla.com");
        assert_eq!(claims["exp"], 1_000 + 12 * 3600);
    }

    #[test]
    fn only_known_push_services_with_valid_keys_parse() {
        let sub = |ep: &str, auth: &str| {
            json!({ "endpoint": ep, "keys": {
                "p256dh": "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
                "auth": auth } })
            .to_string()
        };
        let auth = "BTBZMqHH6r4Tts7J_aSIgg";
        assert!(parse(&sub("https://web.push.apple.com/QX", auth)).is_some());
        assert!(parse(&sub("https://fcm.googleapis.com/fcm/send/x", "BTBZ")).is_none());
        assert!(parse(&sub("http://fcm.googleapis.com/fcm/send/x", auth)).is_none());
        assert!(parse(&sub("https://169.254.169.254/latest", auth)).is_none());
        assert!(parse(&sub("https://evil.example/x.googleapis.com", auth)).is_none());
        assert!(parse(&sub("https://storage.googleapis.com/bucket", auth)).is_none());
        assert!(
            parse(&sub(
                "https://wns2-db5p.notify.windows.com/w/?token=x",
                auth
            ))
            .is_some()
        );
        assert!(
            parse(&sub(
                "https://updates.push.services.mozilla.com/wpush/v2/x",
                auth
            ))
            .is_some()
        );
        assert!(parse("fcm-token-not-json").is_none());
    }

    #[test]
    fn payload_links_the_chat_and_stays_in_one_record() {
        let data = Map::from_iter([
            ("sessionId".to_owned(), Value::from("s 1")),
            ("workspaceId".to_owned(), Value::from("w&2")),
        ]);
        let v: Value = serde_json::from_slice(&payload("T", &"é".repeat(2000), &data)).unwrap();
        assert_eq!(v["url"], "/chat?session=s+1&workspace=w%262");
        assert_eq!(v["tag"], "s 1");
        let none = Map::from_iter([("sessionId".to_owned(), Value::from("s"))]);
        let v: Value = serde_json::from_slice(&payload("T", "hi", &none)).unwrap();
        assert_eq!(
            (v["url"].as_str(), v["body"].as_str()),
            (Some("/chat?session=s&workspace="), Some("hi"))
        );
        // Quotes and control characters grow up to six-fold when escaped.
        for body in [
            "\"".repeat(5000),
            "\u{1}".repeat(5000),
            "a\n\u{7f}é\\".repeat(900),
        ] {
            let out = payload(&"\u{2}".repeat(500), &body, &data);
            assert!(out.len() <= MAX_PLAINTEXT, "{}", out.len());
            let v: Value = serde_json::from_slice(&out).unwrap();
            assert!(!v["body"].as_str().unwrap().is_empty());
            assert!(out.len() > MAX_PLAINTEXT - 16, "cut no more than needed");
        }
    }
}
