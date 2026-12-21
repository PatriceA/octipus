//! The gateway event hub's in-process half: the typed event bus with its
//! per-session replay buffer (`src/core/gateway/event-bus.ts`), the
//! `chat.delta` coalescer (`delta-coalescer.ts`) and `GatewayHub`'s
//! publish path (`hub.ts` `publishEvent` / `deliver`: event ids, timestamps).
//!
//! The WebSocket connections, auth and subscriptions of a socket are not
//! here: they arrive with the native `/gateway` (item c9764a53), which
//! subscribes a fan-out handler to [`EventBus`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};

/// Patterns that also get a dedicated per-session replay buffer.
pub const RECORDED_TYPE_PATTERNS: [&str; 1] = ["swarm.*"];
/// Event types never kept for replay (a spoken line or streamed text).
const UNRECORDED_TYPES: [&str; 2] = ["voice.speak", "chat.delta"];
/// Default `gateway.replayMaxSessions`.
pub const DEFAULT_MAX_SESSIONS: usize = 500;
/// A session nothing was published to for this long loses its buffer.
pub const REPLAY_IDLE_TTL_MS: i64 = 30 * 60_000;
/// Largest payload (approximate characters) kept for replay.
pub const MAX_REPLAY_PAYLOAD_CHARS: i64 = 64_000;
/// Events kept per session (and per recorded pattern and session).
const MAX_REPLAY_PER_SESSION: usize = 200;
/// How long streamed text waits for more before it goes out.
pub const DELTA_FLUSH_MS: u64 = 40;
/// Buffered text at which a delta goes out without waiting.
pub const DELTA_FLUSH_CHARS: usize = 512;

/// Node's `matchesPattern`: `*`, an exact type, or a `prefix.*` namespace.
#[must_use]
pub fn matches_pattern(event_type: &str, pattern: &str) -> bool {
    if pattern == "*" || pattern == event_type {
        return true;
    }
    pattern.strip_suffix(".*").is_some_and(|prefix| {
        event_type.len() > prefix.len()
            && event_type.starts_with(prefix)
            && event_type.as_bytes()[prefix.len()] == b'.'
    })
}

/// An event before the hub stamps it (`Omit<UserGatewayEvent, 'id' | 'timestamp'>`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub payload: Value,
}

impl NewEvent {
    #[must_use]
    pub fn new(
        kind: impl Into<String>,
        source: impl Into<String>,
        user_id: Option<&str>,
        session_id: Option<&str>,
        payload: Value,
    ) -> Self {
        Self {
            kind: kind.into(),
            source: source.into(),
            user_id: user_id.map(str::to_owned),
            session_id: session_id.map(str::to_owned),
            payload,
        }
    }
}

/// A published gateway event, as it goes over the wire.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GatewayEvent {
    #[serde(flatten)]
    pub event: NewEvent,
    pub id: String,
    /// Milliseconds since the epoch (`Date.now()`).
    pub timestamp: i64,
}

impl GatewayEvent {
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.event.kind
    }

    /// The event as a JSON value (the `event` of a gateway `event` frame).
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Node's `exceedsChars`: whether `value` serializes to more than `limit`
/// characters, roughly (UTF-16 units of strings and keys, 8 per scalar).
fn exceeds_chars(value: &Value, limit: i64) -> bool {
    let mut remaining = limit;
    let mut stack = vec![value];
    while let Some(item) = stack.pop() {
        match item {
            Value::String(s) => remaining -= utf16_len(s),
            Value::Array(items) => {
                remaining -= i64::try_from(items.len()).unwrap_or(i64::MAX);
                if remaining < 0 {
                    return true;
                }
                stack.extend(items);
            }
            Value::Object(map) => {
                for (key, child) in map {
                    remaining -= utf16_len(key) + 1;
                    stack.push(child);
                }
            }
            _ => remaining -= 8,
        }
        if remaining < 0 {
            return true;
        }
    }
    false
}

fn utf16_len(s: &str) -> i64 {
    i64::try_from(s.encode_utf16().count()).unwrap_or(i64::MAX)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A handler that panicked leaves consistent data behind: every update
    // here is a single push/remove.
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A bus subscriber. Called outside the bus's lock, so it may publish.
pub type Handler = Arc<dyn Fn(&GatewayEvent) + Send + Sync>;

struct SessionReplay {
    events: Vec<GatewayEvent>,
    last_at: i64,
}

#[derive(Default)]
struct BusState {
    /// Patterns in first-subscription order, each with its handlers.
    handlers: Vec<(String, Vec<(u64, Handler)>)>,
    /// Sessions in recency order, least recently published-to first.
    // ponytail: linear lookups over at most `replayMaxSessions` (500)
    // entries; an ordered map if that cap grows a lot.
    replay: Vec<(String, SessionReplay)>,
    /// `pattern -> sessionId -> events`.
    pattern_replay: HashMap<&'static str, HashMap<String, Vec<GatewayEvent>>>,
    next_handler: u64,
    published: u64,
}

impl BusState {
    fn clear_replay(&mut self, session_id: &str) {
        self.replay.retain(|(id, _)| id != session_id);
        for sessions in self.pattern_replay.values_mut() {
            sessions.remove(session_id);
        }
    }
}

/// The bus's counters (`getStats`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BusStats {
    pub total_published: u64,
    pub active_subscriptions: usize,
    pub replay_buffer_sessions: usize,
}

/// What a reconnecting client gets (`replaySince`).
#[derive(Debug, Clone, PartialEq)]
pub struct Replay {
    pub events: Vec<GatewayEvent>,
    /// The cursor is not in the buffer: the events cannot bridge the gap.
    pub gap: bool,
}

/// Node's `GatewayEventBus`: pattern subscriptions and the per-session
/// replay buffer.
pub struct EventBus {
    state: Mutex<BusState>,
    max_sessions: AtomicUsize,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SESSIONS)
    }
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventBus")
            .field("stats", &self.stats())
            .finish()
    }
}

impl EventBus {
    #[must_use]
    pub fn new(max_sessions: usize) -> Self {
        Self {
            state: Mutex::default(),
            max_sessions: AtomicUsize::new(max_sessions),
        }
    }

    /// `gateway.replayMaxSessions` changed; applies to the next publish.
    pub fn set_max_sessions(&self, max: usize) {
        self.max_sessions.store(max, Ordering::Relaxed);
    }

    /// Subscribe to events matching `pattern`; the token unsubscribes.
    pub fn subscribe(&self, pattern: &str, handler: Handler) -> u64 {
        let mut s = lock(&self.state);
        s.next_handler += 1;
        let token = s.next_handler;
        match s.handlers.iter_mut().find(|(p, _)| p == pattern) {
            Some((_, list)) => list.push((token, handler)),
            None => s
                .handlers
                .push((pattern.to_owned(), vec![(token, handler)])),
        }
        token
    }

    /// Remove the subscription `token` (a pattern left empty goes with it).
    pub fn unsubscribe(&self, token: u64) {
        let mut s = lock(&self.state);
        for (_, list) in &mut s.handlers {
            list.retain(|(t, _)| *t != token);
        }
        s.handlers.retain(|(_, list)| !list.is_empty());
    }

    /// Store `event` for replay and deliver it to the matching subscribers.
    pub fn publish(&self, event: &GatewayEvent) {
        self.publish_at(event, now_ms());
    }

    /// [`Self::publish`] at the clock reading `now` (milliseconds).
    pub fn publish_at(&self, event: &GatewayEvent, now: i64) {
        let handlers: Vec<Handler> = {
            let mut s = lock(&self.state);
            if let Some(session_id) = event.event.session_id.as_deref().filter(|s| !s.is_empty())
                && !UNRECORDED_TYPES.contains(&event.kind())
            {
                self.record(&mut s, session_id, event, now);
            }
            s.published += 1;
            s.handlers
                .iter()
                .filter(|(pattern, _)| matches_pattern(event.kind(), pattern))
                .flat_map(|(_, list)| list.iter().map(|(_, h)| Arc::clone(h)))
                .collect()
        };
        for handler in handlers {
            // Node catches and logs a throwing handler; a panic is the same.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(event))).is_err() {
                tracing::error!(event_type = event.kind(), "Event handler error");
            }
        }
    }

    fn record(&self, s: &mut BusState, session_id: &str, event: &GatewayEvent, now: i64) {
        // Re-inserted on every publish: the first entry is the least recently
        // active session, the one evicted at the cap.
        let mut entry = match s.replay.iter().position(|(id, _)| id == session_id) {
            Some(i) => s.replay.remove(i).1,
            None => SessionReplay {
                events: Vec::new(),
                last_at: now,
            },
        };
        entry.last_at = now;
        s.replay.push((session_id.to_owned(), entry));
        let cap = self.max_sessions.load(Ordering::Relaxed).max(1);
        while s.replay.len() > cap {
            let oldest = s.replay[0].0.clone();
            s.clear_replay(&oldest);
        }
        while let Some((id, oldest)) = s.replay.first() {
            if now - oldest.last_at <= REPLAY_IDLE_TTL_MS {
                break;
            }
            let id = id.clone();
            s.clear_replay(&id);
        }
        let oversized = exceeds_chars(&event.event.payload, MAX_REPLAY_PAYLOAD_CHARS);
        // Eviction runs from the front; this session is the last entry.
        if let Some((_, entry)) = s.replay.iter_mut().find(|(id, _)| id == session_id) {
            push_capped(&mut entry.events, event, oversized);
        }
        for pattern in RECORDED_TYPE_PATTERNS {
            if !matches_pattern(event.kind(), pattern) {
                continue;
            }
            let buffer = s
                .pattern_replay
                .entry(pattern)
                .or_default()
                .entry(session_id.to_owned())
                .or_default();
            push_capped(buffer, event, oversized);
        }
    }

    /// The events of `session_id` after `after_event_id`, and whether the
    /// cursor fell out of the buffer.
    #[must_use]
    pub fn replay_since(&self, session_id: &str, after_event_id: Option<&str>) -> Replay {
        let s = lock(&self.state);
        let buffer = session_events(&s, session_id);
        let Some(after) = after_event_id.filter(|a| !a.is_empty()) else {
            return Replay {
                events: buffer.to_vec(),
                gap: false,
            };
        };
        match buffer.iter().position(|e| e.id == after) {
            Some(i) => Replay {
                events: buffer[i + 1..].to_vec(),
                gap: false,
            },
            None => Replay {
                events: buffer.to_vec(),
                gap: true,
            },
        }
    }

    /// `getReplay`: like [`Self::replay_since`], an unknown cursor giving all.
    #[must_use]
    pub fn get_replay(&self, session_id: &str, after_event_id: Option<&str>) -> Vec<GatewayEvent> {
        let s = lock(&self.state);
        after(session_events(&s, session_id), after_event_id)
    }

    /// The dedicated buffer of a recorded pattern (`swarm.*`) for a session.
    #[must_use]
    pub fn get_replay_by_pattern(
        &self,
        pattern: &str,
        session_id: &str,
        after_event_id: Option<&str>,
    ) -> Vec<GatewayEvent> {
        let s = lock(&self.state);
        let buffer = s
            .pattern_replay
            .get(pattern)
            .and_then(|sessions| sessions.get(session_id))
            .map_or(&[][..], Vec::as_slice);
        after(buffer, after_event_id)
    }

    /// Drop a session's replay buffers.
    pub fn clear_replay(&self, session_id: &str) {
        lock(&self.state).clear_replay(session_id);
    }

    #[must_use]
    pub fn stats(&self) -> BusStats {
        let s = lock(&self.state);
        BusStats {
            total_published: s.published,
            active_subscriptions: s.handlers.iter().map(|(_, l)| l.len()).sum(),
            replay_buffer_sessions: s.replay.len(),
        }
    }

    /// Remove all subscriptions and buffers.
    pub fn destroy(&self) {
        let mut s = lock(&self.state);
        s.handlers.clear();
        s.replay.clear();
        s.pattern_replay.clear();
    }
}

fn session_events<'a>(s: &'a BusState, session_id: &str) -> &'a [GatewayEvent] {
    s.replay
        .iter()
        .find(|(id, _)| id == session_id)
        .map_or(&[][..], |(_, e)| e.events.as_slice())
}

fn after(buffer: &[GatewayEvent], after_event_id: Option<&str>) -> Vec<GatewayEvent> {
    if let Some(a) = after_event_id.filter(|a| !a.is_empty())
        && let Some(i) = buffer.iter().position(|e| e.id == a)
    {
        return buffer[i + 1..].to_vec();
    }
    buffer.to_vec()
}

/// An oversized event is not stored, and nothing before it stays.
fn push_capped(buffer: &mut Vec<GatewayEvent>, event: &GatewayEvent, oversized: bool) {
    if oversized {
        buffer.clear();
        return;
    }
    buffer.push(event.clone());
    if buffer.len() > MAX_REPLAY_PER_SESSION {
        buffer.remove(0);
    }
}

struct PendingDelta {
    key: String,
    event: NewEvent,
    iteration: f64,
    text: String,
}

/// Node's `DeltaCoalescer`, without its timer: merges the `chat.delta`
/// events of one user, session and agent into fewer, larger ones. Every
/// method returns the events to emit now, in order; [`Self::push`] also
/// says whether held text now waits for a flush.
#[derive(Default)]
pub struct DeltaCoalescer {
    pending: Vec<PendingDelta>,
    max_chars: usize,
}

impl DeltaCoalescer {
    #[must_use]
    pub fn new(max_chars: usize) -> Self {
        Self {
            pending: Vec::new(),
            max_chars,
        }
    }

    /// Take `event`; returns what goes out now and whether text is held.
    pub fn push(&mut self, event: NewEvent) -> (Vec<NewEvent>, bool) {
        let Some(delta) = event
            .payload
            .get("delta")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            // Not a text slice this can merge: keep its place in the stream.
            let mut out = self.flush_user(event.user_id.as_deref().unwrap_or_default());
            out.push(event);
            return (out, !self.pending.is_empty());
        };
        let agent = event
            .payload
            .get("agentId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let iteration = event
            .payload
            .get("iteration")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let key = format!(
            "{}\0{}\0{agent}",
            event.user_id.as_deref().unwrap_or_default(),
            event.session_id.as_deref().unwrap_or_default()
        );
        let mut out = Vec::new();
        let mut index = self.pending.iter().position(|p| p.key == key);
        #[allow(clippy::float_cmp)] // Node compares the numbers with `!==`.
        if let Some(i) = index
            && self.pending[i].iteration != iteration
        {
            out.push(merged(self.pending.remove(i)));
            index = None;
        }
        let i = if let Some(i) = index {
            self.pending[i].text.push_str(&delta);
            i
        } else {
            self.pending.push(PendingDelta {
                key,
                event,
                iteration,
                text: delta,
            });
            self.pending.len() - 1
        };
        if utf16_len(&self.pending[i].text) >= i64::try_from(self.max_chars).unwrap_or(i64::MAX) {
            out.push(merged(self.pending.remove(i)));
        }
        (out, !self.pending.is_empty())
    }

    /// `userId`'s held text, now.
    pub fn flush_user(&mut self, user_id: &str) -> Vec<NewEvent> {
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p| p.event.user_id.as_deref().unwrap_or_default() == user_id);
        self.pending = rest;
        mine.into_iter().map(merged).collect()
    }

    /// All held text, now.
    pub fn flush_all(&mut self) -> Vec<NewEvent> {
        std::mem::take(&mut self.pending)
            .into_iter()
            .map(merged)
            .collect()
    }
}

fn merged(p: PendingDelta) -> NewEvent {
    let mut event = p.event;
    let mut payload = match event.payload {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    payload.insert("delta".into(), Value::String(p.text));
    event.payload = Value::Object(payload);
    event
}

/// Event ids: a random per-process prefix and a base-36 sequence (Node's
/// `nextEventId`, `<12 hex><seq>`).
struct EventIds {
    prefix: String,
    seq: AtomicU64,
}

impl EventIds {
    fn new() -> Self {
        let bytes = uuid::Uuid::new_v4().into_bytes();
        Self {
            prefix: uuid::Uuid::from_bytes(bytes).simple().to_string()[..12].to_owned(),
            seq: AtomicU64::new(0),
        }
    }

    fn next(&self) -> String {
        let mut n = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut digits = Vec::new();
        while n > 0 {
            let d = u8::try_from(n % 36).unwrap_or(0);
            digits.push(if d < 10 { b'0' + d } else { b'a' + d - 10 });
            n /= 36;
        }
        digits.reverse();
        format!("{}{}", self.prefix, String::from_utf8_lossy(&digits))
    }
}

struct Deltas {
    coalescer: DeltaCoalescer,
    timer_armed: bool,
}

/// The publish side of Node's `GatewayHub`: stamps events with an id and
/// time, merges streamed text, and publishes into the [`EventBus`]. Every
/// event goes to the bus; delivering it to the owner's sockets is a bus
/// subscriber of the native gateway.
pub struct Hub {
    bus: EventBus,
    ids: EventIds,
    deltas: Mutex<Deltas>,
    flush_after: Duration,
    me: Weak<Hub>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("bus", &self.bus)
            .finish_non_exhaustive()
    }
}

impl Hub {
    /// A hub whose replay buffer keeps up to `max_sessions` sessions.
    #[must_use]
    pub fn new(max_sessions: usize) -> Arc<Self> {
        Self::with_timing(
            max_sessions,
            Duration::from_millis(DELTA_FLUSH_MS),
            DELTA_FLUSH_CHARS,
        )
    }

    /// [`Self::new`] with the coalescer's wait and size limit.
    #[must_use]
    pub fn with_timing(max_sessions: usize, flush_after: Duration, max_chars: usize) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            bus: EventBus::new(max_sessions),
            ids: EventIds::new(),
            deltas: Mutex::new(Deltas {
                coalescer: DeltaCoalescer::new(max_chars),
                timer_armed: false,
            }),
            flush_after,
            me: me.clone(),
        })
    }

    #[must_use]
    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    /// Publish an event of its user. `chat.delta` text is held briefly and
    /// merged; any other event first flushes that user's held text, so it
    /// never overtakes the text before it.
    pub fn publish_event(&self, event: NewEvent) {
        let out = {
            let mut d = lock(&self.deltas);
            if event.kind == "chat.delta" {
                let (out, holding) = d.coalescer.push(event);
                if holding && !d.timer_armed {
                    d.timer_armed = self.arm_timer();
                }
                out
            } else {
                let mut out = d
                    .coalescer
                    .flush_user(event.user_id.as_deref().unwrap_or_default());
                out.push(event);
                out
            }
        };
        for e in out {
            self.deliver(e);
        }
    }

    /// Send all held streamed text now (timer, tests, shutdown).
    pub fn flush_deltas(&self) {
        let out = {
            let mut d = lock(&self.deltas);
            d.timer_armed = false;
            d.coalescer.flush_all()
        };
        for e in out {
            self.deliver(e);
        }
    }

    /// Schedule a flush; without a runtime the text waits for the next event.
    fn arm_timer(&self) -> bool {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let me = self.me.clone();
        let wait = self.flush_after;
        rt.spawn(async move {
            tokio::time::sleep(wait).await;
            if let Some(hub) = me.upgrade() {
                hub.flush_deltas();
            }
        });
        true
    }

    fn deliver(&self, event: NewEvent) {
        let full = GatewayEvent {
            event,
            id: self.ids.next(),
            timestamp: now_ms(),
        };
        self.bus.publish(&full);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_like_node() {
        assert!(matches_pattern("chat.delta", "*"));
        assert!(matches_pattern("chat.delta", "chat.*"));
        assert!(matches_pattern("chat.delta", "chat.delta"));
        assert!(!matches_pattern("chatter.x", "chat.*"));
        assert!(!matches_pattern("chat", "chat.*"));
        assert!(matches_pattern("chat.a.b", "chat.*"));
    }

    #[test]
    fn event_ids_are_prefix_and_base36_sequence() {
        let ids = EventIds::new();
        let first = ids.next();
        assert_eq!(first.len(), 13);
        assert!(first.ends_with('1'));
        for _ in 0..34 {
            ids.next();
        }
        assert_eq!(&ids.next()[12..], "10");
    }

    #[test]
    fn exceeds_chars_counts_like_node() {
        assert!(!exceeds_chars(&serde_json::json!({"a": "xy"}), 4));
        assert!(exceeds_chars(&serde_json::json!({"a": "xyz"}), 4));
        assert!(exceeds_chars(&serde_json::json!([1]), 8));
        assert!(!exceeds_chars(&serde_json::json!("😀"), 2));
    }
}
