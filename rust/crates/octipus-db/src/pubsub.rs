//! `LISTEN`/`NOTIFY` pub/sub shared with Node: the channel naming, payload
//! encoding and large-message spill of `PostgresStorageProvider.createPubSub`
//! (src/db/storage/postgres-provider.ts). A message published by either side
//! reaches subscribers on both.

use std::sync::OnceLock;
use std::time::Instant;

use serde_json::Value;
use sqlx::PgPool;
use sqlx::postgres::{PgListener, PgPoolOptions};

use crate::{kv, queue};

/// Payloads above this many UTF-8 bytes go through `kv_store` (NOTIFY caps
/// at 8000 bytes).
const SPILL_ABOVE: usize = 7000;
const SPILL_TTL_SECS: i64 = 300;

/// `channelIdentifier`: a Postgres identifier for `channel`. A name made of
/// `[A-Za-z0-9_]` and at most 63 long is lowercased; anything else is
/// sanitised, cut to 50 and suffixed with Node's 31-hash in base 36, so two
/// long names sharing a prefix stay apart.
#[must_use]
pub fn channel_identifier(channel: &str) -> String {
    // JS works on UTF-16 code units: a non-BMP char is two `_`.
    let units: Vec<u16> = channel.encode_utf16().collect();
    let safe: String = units
        .iter()
        .map(|&u| match u8::try_from(u) {
            Ok(b) if b.is_ascii_alphanumeric() || b == b'_' => char::from(b.to_ascii_lowercase()),
            _ => '_',
        })
        .collect();
    let plain = units
        .iter()
        .all(|&u| u8::try_from(u).is_ok_and(|b| b.is_ascii_alphanumeric() || b == b'_'));
    if plain && safe.len() <= 63 {
        return safe;
    }
    let hash = units
        .iter()
        .fold(0_i32, |h, &u| h.wrapping_mul(31).wrapping_add(i32::from(u)));
    format!(
        "{}_{}",
        &safe[..safe.len().min(50)],
        base36(hash.cast_unsigned())
    )
}

fn base36(mut n: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Node's wire form: a string as-is, anything else as JSON.
fn serialize(message: &Value) -> String {
    match message {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Publish `message` on `channel`. Above 7000 bytes the body is spilled to
/// `kv_store` for 5 minutes and the notification carries `{"__spill": key}`.
///
/// # Errors
/// The database error.
pub async fn publish(db: &PgPool, channel: &str, message: &Value) -> Result<(), sqlx::Error> {
    let serialized = serialize(message);
    let payload = if serialized.len() > SPILL_ABOVE {
        // Node: `pubsub:spill:<channel>:<Date.now()>:<µs of performance.now()>`.
        static START: OnceLock<Instant> = OnceLock::new();
        let micros = START.get_or_init(Instant::now).elapsed().as_micros();
        let key = format!("pubsub:spill:{channel}:{}:{micros}", queue::now_ms());
        kv::set(db, &key, &serialized, SPILL_TTL_SECS).await?;
        serde_json::json!({ "__spill": key }).to_string()
    } else {
        serialized
    };
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(channel_identifier(channel))
        .bind(payload)
        .execute(db)
        .await
        .map(drop)
}

/// A dedicated `LISTEN` connection (Node's separate client). It lives in its
/// own one-connection pool built from the query pool's connect options, so a
/// live subscriber never takes query-pool capacity and `PgPool::close` on the
/// query pool does not wait for it.
pub struct Subscriber {
    listener: PgListener,
    db: PgPool,
}

impl Subscriber {
    /// # Errors
    /// The database error.
    pub async fn connect(db: &PgPool) -> Result<Self, sqlx::Error> {
        // PgListener reacquires from this pool after a lost connection.
        let own = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(db.options().get_acquire_timeout())
            .connect_lazy_with((*db.connect_options()).clone());
        Ok(Self {
            listener: PgListener::connect_with(&own).await?,
            db: db.clone(),
        })
    }

    /// # Errors
    /// The database error.
    pub async fn subscribe(&mut self, channel: &str) -> Result<(), sqlx::Error> {
        self.listener.listen(&channel_identifier(channel)).await
    }

    /// # Errors
    /// The database error.
    pub async fn unsubscribe(&mut self, channel: &str) -> Result<(), sqlx::Error> {
        self.listener.unlisten(&channel_identifier(channel)).await
    }

    /// Next message: `(channel identifier, message)`, a spilled body read
    /// back from `kv_store`. A spill that expired before it was read is
    /// skipped, as in Node's `dispatch`.
    ///
    /// # Errors
    /// The database error.
    pub async fn recv(&mut self) -> Result<(String, Value), sqlx::Error> {
        loop {
            if let Some(message) = self.try_recv().await? {
                return Ok(message);
            }
        }
    }

    /// [`recv`](Self::recv), but `Ok(None)` once the connection was lost:
    /// the listener has reconnected and listens again, and whatever was
    /// published in between is gone. A caller holding state derived from
    /// the messages must re-read it.
    ///
    /// # Errors
    /// The database error.
    pub async fn try_recv(&mut self) -> Result<Option<(String, Value)>, sqlx::Error> {
        loop {
            let Some(note) = self.listener.try_recv().await? else {
                return Ok(None);
            };
            let message = queue::parse_payload(note.payload());
            let spill = message.get("__spill").and_then(Value::as_str);
            let Some(key) = spill else {
                return Ok(Some((note.channel().to_owned(), message)));
            };
            if let Some(raw) = kv::get(&self.db, key).await? {
                return Ok(Some((
                    note.channel().to_owned(),
                    queue::parse_payload(&raw),
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_identifier_matches_node() {
        // Expected values computed with Node's channelIdentifier.
        assert_eq!(channel_identifier("settings_changed"), "settings_changed");
        assert_eq!(channel_identifier("Task_State"), "task_state");
        assert_eq!(
            channel_identifier("settings:changed"),
            "settings_changed_1ufqc0t"
        );
        assert_eq!(
            channel_identifier(&"a".repeat(64)),
            format!("{}_{}", "a".repeat(50), "vv7y80")
        );
        assert_eq!(channel_identifier(&"a".repeat(63)), "a".repeat(63));
        assert_eq!(channel_identifier("ü😀"), "____176u7");
    }

    #[test]
    fn strings_publish_raw_and_values_as_json() {
        assert_eq!(serialize(&Value::String("x".into())), "x");
        assert_eq!(serialize(&serde_json::json!({"a": [1]})), r#"{"a":[1]}"#);
    }
}
