//! `/api/logs` (src/api/routes/logs.ts) over the in-process ring buffer of
//! log records (src/utils/log-stream.ts): the last 2000 records, counters by
//! level and component, errors in the last minute, the top error messages,
//! per-tool and per-provider rollups, and an SSE stream of new records.
//! Admins only.
//!
//! The buffer is fed with this process's JSON log lines through [`LogSink`]
//! (a `std::io::Write`), which the binary adds as a second JSON writer of its
//! log subscriber. A `tracing` JSON line (`timestamp`, `level`, `target`,
//! `fields`) is read as pino's shape: `time`, a lower-case `level`, `msg`
//! from `fields.message`, the other fields flat, `component` from `target`
//! unless a field names one.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Body;
use axum::extract::RawQuery;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use super::notifications::query_map;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Principal, Reply};

const MAX_BUFFER: usize = 2000;
const ERROR_WINDOW_MS: u128 = 60_000;
const MAX_ERROR_KEYS: usize = 200;
const MAX_ERROR_TIMESTAMPS: usize = 10_000;

#[derive(Default)]
struct Tool {
    calls: u64,
    errors: u64,
    total_ms: f64,
}

struct Ring {
    buffer: VecDeque<Value>,
    errors: VecDeque<u128>,
    top: HashMap<String, (u64, i64)>,
    tools: HashMap<String, Tool>,
    providers: HashMap<String, (u64, u64)>,
    total: u64,
    by_level: Map<String, Value>,
    by_component: Map<String, Value>,
    started: Instant,
    /// The partial line of the last write.
    pending: Vec<u8>,
}

static RING: LazyLock<Mutex<Ring>> = LazyLock::new(|| {
    Mutex::new(Ring {
        buffer: VecDeque::new(),
        errors: VecDeque::new(),
        top: HashMap::new(),
        tools: HashMap::new(),
        providers: HashMap::new(),
        total: 0,
        by_level: Map::new(),
        by_component: Map::new(),
        started: Instant::now(),
        pending: vec![],
    })
});
static EVENTS: LazyLock<broadcast::Sender<Value>> = LazyLock::new(|| broadcast::channel(1024).0);

fn ring() -> MutexGuard<'static, Ring> {
    RING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn bump(m: &mut Map<String, Value>, key: &str) {
    let n = m.get(key).and_then(Value::as_u64).unwrap_or(0) + 1;
    m.insert(key.to_owned(), json!(n));
}

/// pino's `levelName` for a numeric level.
fn level_name(n: f64) -> &'static str {
    match n {
        n if n >= 60.0 => "fatal",
        n if n >= 50.0 => "error",
        n if n >= 40.0 => "warn",
        n if n >= 30.0 => "info",
        n if n >= 20.0 => "debug",
        _ => "trace",
    }
}

/// One JSON log line as a pino-shaped record, or `None` for anything else.
fn record(line: &str) -> Option<Value> {
    let Value::Object(mut raw) = serde_json::from_str::<Value>(line.trim()).ok()? else {
        return None;
    };
    // A `tracing` line: flatten `fields`, rename the members pino names differently.
    if let Some(Value::Object(fields)) = raw.remove("fields") {
        for (k, v) in fields {
            let k = if k == "message" { "msg".to_owned() } else { k };
            raw.insert(k, v);
        }
        if let Some(t) = raw.remove("timestamp") {
            raw.insert("time".into(), t);
        }
        if !raw.contains_key("component")
            && let Some(t) = raw.get("target").cloned()
        {
            raw.insert("component".into(), t);
        }
    }
    let level = match raw.get("level") {
        Some(Value::Number(n)) => level_name(n.as_f64().unwrap_or(0.0)).to_owned(),
        Some(Value::String(s)) => s.to_lowercase(),
        Some(v) => octipus_models::js::stringify(v),
        None => "info".into(),
    };
    raw.insert("level".into(), json!(level));
    Some(Value::Object(raw))
}

impl Ring {
    fn prune(&mut self, now: u128) {
        while self
            .errors
            .front()
            .is_some_and(|t| now - t > ERROR_WINDOW_MS)
        {
            self.errors.pop_front();
        }
        while self.errors.len() > MAX_ERROR_TIMESTAMPS {
            self.errors.pop_front();
        }
    }

    /// `ingest`.
    fn ingest(&mut self, rec: Value) {
        let level = rec["level"].as_str().unwrap_or("info").to_owned();
        self.buffer.push_back(rec.clone());
        if self.buffer.len() > MAX_BUFFER {
            self.buffer.pop_front();
        }
        self.total += 1;
        bump(&mut self.by_level, &level);
        if let Some(c) = rec["component"].as_str() {
            bump(&mut self.by_component, c);
        }
        let is_error = level == "error" || level == "fatal";
        if is_error {
            let now = self.started.elapsed().as_millis();
            self.errors.push_back(now);
            self.prune(now);
            let key = rec["msg"]
                .as_str()
                .filter(|m| !m.is_empty())
                .unwrap_or("(no message)")
                .to_owned();
            if let Some(e) = self.top.get_mut(&key) {
                e.0 += 1;
                e.1 = now_ms();
            } else if self.top.len() < MAX_ERROR_KEYS {
                self.top.insert(key, (1, now_ms()));
            }
        }
        if let Some(t) = rec["tool"].as_str() {
            let s = self.tools.entry(t.to_owned()).or_default();
            s.calls += 1;
            s.errors += u64::from(is_error);
            if let Some(ms) = rec["durationMs"].as_f64() {
                s.total_ms += ms;
            }
        }
        if let Some(p) = rec["provider"].as_str() {
            let s = self.providers.entry(p.to_owned()).or_default();
            s.0 += 1;
            s.1 += u64::from(is_error);
        }
        let _ = EVENTS.send(rec);
    }
}

/// The log subscriber's second writer: every complete JSON line goes into
/// the ring buffer (`ringBufferStream`).
#[derive(Clone, Copy, Default)]
pub struct LogSink;

impl Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut r = ring();
        r.pending.extend_from_slice(buf);
        while let Some(at) = r.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = r.pending.drain(..=at).collect();
            if let Some(rec) = record(&String::from_utf8_lossy(&line)) {
                r.ingest(rec);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `getRecent(limit)`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn recent(limit: f64) -> Vec<Value> {
    let r = ring();
    // `Math.max(1, Math.min(MAX_BUFFER, limit))`: `NaN` stays `NaN`, and
    // `slice(-NaN)` is the whole buffer.
    let n = if limit.is_nan() {
        r.buffer.len()
    } else {
        limit.clamp(1.0, MAX_BUFFER as f64) as usize
    };
    r.buffer
        .iter()
        .skip(r.buffer.len().saturating_sub(n))
        .cloned()
        .collect()
}

/// `getStats()`.
#[allow(clippy::cast_precision_loss)]
fn stats() -> Value {
    let mut r = ring();
    let now = r.started.elapsed().as_millis();
    r.prune(now);
    let uptime = (now / 1000).max(1) as f64;
    let mut top: Vec<_> = r
        .top
        .iter()
        .map(|(m, (c, l))| (m.clone(), *c, *l))
        .collect();
    top.sort_by_key(|t| std::cmp::Reverse(t.1));
    top.truncate(10);
    let mut tools: Vec<_> = r.tools.iter().collect();
    tools.sort_by_key(|t| std::cmp::Reverse(t.1.calls));
    let mut providers: Vec<_> = r.providers.iter().collect();
    providers.sort_by_key(|t| std::cmp::Reverse(t.1.0));
    let rate = |e: u64, c: u64| if c > 0 { e as f64 / c as f64 } else { 0.0 };
    json!({
        "total": r.total,
        "byLevel": r.by_level,
        "byComponent": r.by_component,
        "errorsLastMinute": r.errors.len(),
        "bufferSize": r.buffer.len(),
        "uptimeSec": uptime,
        "logsPerSecond": octipus_models::js::number(r.total as f64 / uptime),
        "topErrors": top.into_iter().map(|(msg, count, last)| json!({ "msg": msg, "count": count, "lastSeen": last })).collect::<Vec<_>>(),
        "tools": tools.into_iter().map(|(t, s)| json!({
            "tool": t, "calls": s.calls, "errors": s.errors,
            "errorRate": octipus_models::js::number(rate(s.errors, s.calls)),
            "avgMs": if s.calls > 0 { (s.total_ms / s.calls as f64).round() } else { 0.0 },
        })).collect::<Vec<_>>(),
        "providers": providers.into_iter().map(|(p, (c, e))| json!({
            "provider": p, "calls": c, "errors": e,
            "errorRate": octipus_models::js::number(rate(*e, *c)),
        })).collect::<Vec<_>>(),
    })
}

fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(status, body)| Reply::status(status, body))
}

/// `GET /api/logs/recent?limit`.
pub(crate) async fn get_recent(
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Reply {
    if let Some(r) = denied(&p) {
        return r;
    }
    // `Number(query.limit ?? 200)`.
    let limit = query_map(raw.as_deref()).get("limit").map_or(200.0, |l| {
        octipus_models::js::string_to_number(l).unwrap_or(f64::NAN)
    });
    Reply::ok(json!({ "logs": recent(limit) }))
}

/// `GET /api/logs/stats`.
pub(crate) async fn get_stats(Extension(p): Extension<Principal>) -> Reply {
    if let Some(r) = denied(&p) {
        return r;
    }
    Reply::ok(stats())
}

fn event(rec: &Value) -> String {
    format!("data: {rec}\n\n")
}

/// `GET /api/logs/stream`: the last 100 records, then each new one, a ping every 15 s.
pub(crate) async fn stream(Extension(p): Extension<Principal>) -> Response {
    if let Some(r) = denied(&p) {
        return r.into_response();
    }
    let rx = EVENTS.subscribe();
    let backlog = stream::iter(
        recent(100.0)
            .into_iter()
            .map(|r| Ok::<_, std::convert::Infallible>(event(&r))),
    );
    let mut ping = tokio::time::interval(Duration::from_secs(15));
    ping.reset();
    let live = stream::unfold((rx, ping), |(mut rx, mut ping)| async move {
        loop {
            tokio::select! {
                got = rx.recv() => match got {
                    Ok(rec) => return Some((Ok(event(&rec)), (rx, ping))),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return None,
                },
                _ = ping.tick() => return Some((Ok(": ping\n\n".to_owned()), (rx, ping))),
            }
        }
    });
    let mut res = Body::from_stream(futures_util::StreamExt::chain(backlog, live)).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracing_lines_read_as_pino_records() {
        let rec = record(
            r#"{"timestamp":"2026-12-17T08:00:00Z","level":"ERROR","fields":{"message":"boom","tool":"shell","durationMs":5},"target":"octipus_api"}"#,
        )
        .unwrap();
        assert_eq!(rec["level"], "error");
        assert_eq!(rec["msg"], "boom");
        assert_eq!(rec["time"], "2026-12-17T08:00:00Z");
        assert_eq!(rec["component"], "octipus_api");
        assert_eq!(
            record(r#"{"level":50,"msg":"x"}"#).unwrap()["level"],
            "error"
        );
        assert!(record("not json").is_none());

        let mut sink = LogSink;
        sink.write_all(b"{\"level\":\"WARN\",\"fields\":{\"message\":\"half")
            .unwrap();
        sink.write_all(b"\",\"provider\":\"p\"}}\n").unwrap();
        let last = recent(1.0);
        assert_eq!(last[0]["msg"], "half");
        let s = stats();
        assert!(
            s["providers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["provider"] == "p")
        );
        assert!(recent(f64::NAN).len() >= recent(1.0).len());
    }
}
