//! The Node settings the request pipeline reads, held like Node holds them.
//!
//! Node (`SettingsService`, src/config/settings-service.ts, and the runtime
//! config of src/config/runtime-loader.ts) reads every row once at boot
//! (`warmCache`: row > registry env var > default), then changes a value only
//! when a `settings:changed` notification arrives (`refreshConfigKey`). A row
//! written behind the service's back stays invisible until restart, and a
//! settings database outage changes nothing it answers.
//!
//! [`Live`] does the same: one background task listens on
//! `settings:changed`, loads the snapshot once listening, then applies each
//! event. Keys Node fixes at boot are fixed at the first snapshot here:
//! `api.corsOrigins` (the CORS plugin of `createServer`) and the session ages
//! (`SessionManager`'s constructor). Before a first snapshot exists the
//! request goes to Node, which answers from memory.
//!
//! Two additions keep the two processes in step, since each has its own
//! listener: after Node answers a write the front sent ([`Live::settle`]),
//! the front waits until its listener has seen everything committed before
//! the answer, so the client's next native request sees what Node sees. And
//! a lost listener connection reloads the snapshot (boot keys kept): Node's
//! own connection carried the events this one missed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use octipus_core::config::Env;
use octipus_db::pubsub::{self, Subscriber};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::watch;

/// Node's channel (`PUBSUB_CHANNEL`).
const CHANNEL: &str = "settings:changed";
/// Front-only channel; Node never listens on it.
const BARRIER: &str = "octipus-rust:settings-barrier";
/// How long [`Live::settle`] waits for its own notification.
const SETTLE_WAIT: Duration = Duration::from_secs(2);

/// A registry entry: key, value type, environment variable, default.
struct Def {
    key: &'static str,
    kind: Kind,
    env: &'static str,
    default: fn() -> Value,
}

#[derive(Clone, Copy)]
enum Kind {
    Number,
    Boolean,
    StringArray,
    String,
}

const DEFS: &[Def] = &[
    Def {
        key: "artifacts.host",
        kind: Kind::String,
        env: "ARTIFACTS_HOST",
        default: || Value::from(""),
    },
    Def {
        key: "modules.enabled",
        kind: Kind::StringArray,
        env: "MODULES_ENABLED",
        default: || Value::Array(vec![]),
    },
    Def {
        key: "multiuser.auditShadow",
        kind: Kind::Boolean,
        env: "MULTIUSER_AUDIT_SHADOW",
        default: || Value::Bool(true),
    },
    Def {
        key: "security.trustedProxies",
        kind: Kind::StringArray,
        env: "TRUSTED_PROXIES",
        default: || Value::Array(vec![]),
    },
    Def {
        key: "api.corsOrigins",
        kind: Kind::StringArray,
        env: "CORS_ORIGINS",
        default: || Value::Array(vec![Value::from("http://localhost:3001")]),
    },
    Def {
        key: "api.rateLimitMax",
        kind: Kind::Number,
        env: "RATE_LIMIT_MAX",
        default: || Value::from(600),
    },
    Def {
        key: "security.sessionMaxAge",
        kind: Kind::Number,
        env: "SESSION_MAX_AGE",
        default: || Value::from(86_400_000),
    },
    Def {
        key: "security.mobileSessionMaxAge",
        kind: Kind::Number,
        env: "MOBILE_SESSION_MAX_AGE",
        default: || Value::from(2_592_000_000_u64),
    },
];

/// The resolved values the pipeline reads.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Settings {
    pub artifacts_host: String,
    pub modules_enabled: Vec<String>,
    pub audit_shadow: bool,
    pub trusted_proxies: Vec<String>,
    pub cors_origins: Vec<String>,
    /// Whether `cors_origins` were set, not the built-in default.
    pub cors_origins_set: bool,
    /// JS number; `NaN` when the stored text is not a number.
    pub rate_limit_max: f64,
    pub session_max_age_ms: f64,
    pub mobile_session_max_age_ms: f64,
    /// `permissions.rules` as `initPermissionRules` read it at boot; Node
    /// never reloads the rule engine.
    pub permission_rules: Value,
    /// `SettingsService.localCache`: every stored row (by its own value
    /// type), then each registry key without a row (variable, else
    /// default), then each `settings:changed` event's value.
    pub service: HashMap<String, Value>,
}

impl Settings {
    /// Read every stored row (`warmCache`) and resolve every key.
    pub(crate) async fn load(db: &PgPool, env: &Env) -> Result<Self, sqlx::Error> {
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT key, value, value_type FROM settings")
                .fetch_all(db)
                .await?;
        Ok(Self::resolve(&rows, env))
    }

    pub(crate) fn resolve(rows: &[(String, String, String)], env: &Env) -> Self {
        let stored = |key: &str| rows.iter().find(|(k, _, _)| k == key);
        let var = |def: &Def| env.get(def.env).filter(|v| !v.is_empty());
        let get = |key: &str| -> Value {
            let Some(def) = DEFS.iter().find(|d| d.key == key) else {
                return Value::Null;
            };
            let value = match (stored(key), var(def)) {
                (Some((_, raw, value_type)), _) => deserialize(raw, value_type),
                (None, Some(v)) => from_env(v, def.kind),
                (None, None) => (def.default)(),
            };
            // runtime-loader: an empty string whose default is empty falls
            // back to the variable, even over a stored row.
            match (value.as_str(), var(def)) {
                (Some(""), Some(v)) if (def.default)() == "" => Value::from(v.as_str()),
                _ => value,
            }
        };
        // Numbers skip `Value`, which cannot hold `Infinity` (`Number()` can).
        let num = |key: &str| -> f64 {
            let Some(def) = DEFS.iter().find(|d| d.key == key) else {
                return f64::NAN;
            };
            match (stored(key), var(def)) {
                (Some((_, raw, t)), _) if t == "number" => js_number(raw).unwrap_or(f64::NAN),
                (Some((_, raw, t)), _) => number(&deserialize(raw, t)),
                (None, Some(v)) => js_number(v).unwrap_or(f64::NAN),
                (None, None) => number(&(def.default)()),
            }
        };
        let service = service(rows, env);
        Self {
            permission_rules: service
                .get("permissions.rules")
                .cloned()
                .unwrap_or(Value::Null),
            artifacts_host: js_string(&get("artifacts.host")),
            modules_enabled: strings(&get("modules.enabled")),
            audit_shadow: truthy(&get("multiuser.auditShadow")),
            trusted_proxies: strings(&get("security.trustedProxies")),
            cors_origins: strings(&get("api.corsOrigins")),
            cors_origins_set: stored("api.corsOrigins").is_some()
                || env.get("CORS_ORIGINS").is_some_and(|v| !v.is_empty()),
            rate_limit_max: num("api.rateLimitMax"),
            session_max_age_ms: num("security.sessionMaxAge"),
            mobile_session_max_age_ms: num("security.mobileSessionMaxAge"),
            service,
        }
    }

    /// A `settings:changed` event: Node's handler stores the event's value
    /// as the key's config value (`refreshConfigKey`); the pipeline reads
    /// these keys per request. Boot-fixed and other keys stay.
    pub(crate) fn apply(&mut self, key: &str, value: &Value) {
        self.service.insert(key.to_owned(), value.clone());
        match key {
            "artifacts.host" => self.artifacts_host = js_string(value),
            "modules.enabled" => self.modules_enabled = strings(value),
            "multiuser.auditShadow" => self.audit_shadow = truthy(value),
            "security.trustedProxies" => self.trusted_proxies = strings(value),
            "api.rateLimitMax" => self.rate_limit_max = number(value),
            // api.corsOrigins, security.sessionMaxAge,
            // security.mobileSessionMaxAge: fixed at boot.
            _ => {}
        }
    }

    /// Carry the boot-fixed values of the first snapshot into a reload.
    fn keep_boot(&mut self, boot: &Settings) {
        self.cors_origins.clone_from(&boot.cors_origins);
        self.cors_origins_set = boot.cors_origins_set;
        self.session_max_age_ms = boot.session_max_age_ms;
        self.mobile_session_max_age_ms = boot.mobile_session_max_age_ms;
        self.permission_rules.clone_from(&boot.permission_rules);
    }
}

#[derive(Clone)]
enum Snapshot {
    /// The task has not finished its first attempt.
    Loading,
    /// No snapshot yet; the task keeps retrying.
    Down,
    Ready(Arc<Settings>),
}

struct Feed {
    snapshot: watch::Receiver<Snapshot>,
    /// Highest own barrier sequence the listener has passed.
    seen: watch::Receiver<u64>,
}

/// The settings snapshot of one front process and its listener task.
pub(crate) struct Live {
    db: PgPool,
    env: Env,
    /// Started by the first request, which runs inside the runtime.
    feed: OnceLock<Feed>,
    next: Arc<AtomicU64>,
    /// Tells this front's barriers from another front's on the same database.
    nonce: String,
}

impl Live {
    pub(crate) fn new(db: PgPool, env: Env) -> Self {
        static INSTANCE: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Self {
            db,
            env,
            feed: OnceLock::new(),
            next: Arc::new(AtomicU64::new(0)),
            nonce: format!(
                "{}-{nanos}-{}",
                std::process::id(),
                INSTANCE.fetch_add(1, Ordering::Relaxed)
            ),
        }
    }

    fn feed(&self) -> &Feed {
        self.feed.get_or_init(|| {
            let (snapshot_tx, snapshot) = watch::channel(Snapshot::Loading);
            let (seen_tx, seen) = watch::channel(0);
            tokio::spawn(run(Task {
                db: self.db.clone(),
                env: self.env.clone(),
                snapshot: snapshot_tx,
                seen: seen_tx,
                next: Arc::clone(&self.next),
                nonce: self.nonce.clone(),
            }));
            Feed { snapshot, seen }
        })
    }

    /// The process environment (registry variables, `HOME`).
    pub(crate) fn env(&self) -> &Env {
        &self.env
    }

    /// The snapshot, `None` while none could be loaded since start.
    pub(crate) async fn current(&self) -> Option<Arc<Settings>> {
        let mut rx = self.feed().snapshot.clone();
        let state = rx
            .wait_for(|s| !matches!(s, Snapshot::Loading))
            .await
            .ok()?;
        match &*state {
            Snapshot::Ready(s) => Some(Arc::clone(s)),
            Snapshot::Loading | Snapshot::Down => None,
        }
    }

    /// Wakes on every snapshot change (`changed().await`, false once the
    /// listener is gone); read the new values with [`Self::current`].
    pub(crate) fn changes(&self) -> Changes {
        Changes(self.feed().snapshot.clone())
    }

    /// Wait until the listener has applied every settings change committed
    /// before this call. Node publishes a change before it answers, and
    /// Postgres delivers notifications in commit order, so the front's own
    /// notification arriving proves the earlier ones arrived. Bounded as a
    /// whole, pool acquisition and publication included: a saturated pool or
    /// stalled database must not hold the request longer than `SETTLE_WAIT`.
    /// A lost listener reloads instead (see `run`).
    pub(crate) async fn settle(&self) {
        let feed = self.feed();
        if !matches!(*feed.snapshot.borrow(), Snapshot::Ready(_)) {
            return;
        }
        let seq = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let barrier = json!({ "nonce": self.nonce, "seq": seq });
        let mut seen = feed.seen.clone();
        let confirmed = async {
            if let Err(err) = pubsub::publish(&self.db, BARRIER, &barrier).await {
                tracing::debug!(%err, "Settings barrier not published");
                return;
            }
            // A closed listener ends the wait; `run` reloads.
            let _ = seen.wait_for(|s| *s >= seq).await;
        };
        if tokio::time::timeout(SETTLE_WAIT, confirmed).await.is_err() {
            tracing::warn!(seq, "Settings barrier not confirmed in time");
        }
    }
}

/// See [`Live::changes`].
pub(crate) struct Changes(watch::Receiver<Snapshot>);

impl Changes {
    pub(crate) async fn changed(&mut self) -> bool {
        self.0.changed().await.is_ok()
    }
}

struct Task {
    db: PgPool,
    env: Env,
    snapshot: watch::Sender<Snapshot>,
    seen: watch::Sender<u64>,
    next: Arc<AtomicU64>,
    nonce: String,
}

impl Task {
    /// The first attempt failed: requests stop waiting and go to Node. A
    /// snapshot already served stays, like Node's memory.
    fn down(&self, err: &sqlx::Error) {
        tracing::warn!(%err, "Settings snapshot unavailable; retrying");
        self.snapshot.send_if_modified(|s| {
            let first = matches!(s, Snapshot::Loading);
            if first {
                *s = Snapshot::Down;
            }
            first
        });
    }

    fn pass(&self, seq: u64) {
        self.seen.send_if_modified(|s| {
            let up = seq > *s;
            if up {
                *s = seq;
            }
            up
        });
    }

    /// `true`: the event carried no value (a secret key's invalidation),
    /// so the snapshot must be reloaded from the rows.
    fn on_message(&self, channel: &str, message: &Value) -> bool {
        if channel == pubsub::channel_identifier(CHANNEL) {
            // Node's handler ignores an event without a key.
            let Some(key) = message.get("key").and_then(Value::as_str) else {
                return false;
            };
            if key.is_empty() {
                return false;
            }
            let Some(value) = message.get("value") else {
                return true;
            };
            self.snapshot.send_modify(|s| {
                if let Snapshot::Ready(cur) = s {
                    let mut next = Settings::clone(cur);
                    next.apply(key, value);
                    *cur = Arc::new(next);
                }
            });
        } else if message.get("nonce").and_then(Value::as_str) == Some(self.nonce.as_str())
            && let Some(seq) = message.get("seq").and_then(Value::as_u64)
        {
            self.pass(seq);
        }
        false
    }
}

async fn listen(db: &PgPool) -> Result<Subscriber, sqlx::Error> {
    let mut sub = Subscriber::connect(db).await?;
    sub.subscribe(CHANNEL).await?;
    sub.subscribe(BARRIER).await?;
    Ok(sub)
}

fn backoff(pause: Duration) -> Duration {
    (pause * 2).clamp(Duration::from_millis(500), Duration::from_secs(30))
}

/// Listen first, then load: events committed during the load wait in the
/// listener and are applied after it, so none falls between the two.
/// Ends when the [`Live`] is dropped.
async fn run(task: Task) {
    let mut sub: Option<Subscriber> = None;
    let mut stale = true;
    let mut pause = Duration::ZERO;
    loop {
        if !pause.is_zero() {
            tokio::select! {
                () = task.snapshot.closed() => return,
                () = tokio::time::sleep(pause) => {}
            }
        }
        let mut current = match sub.take() {
            Some(s) => s,
            None => match listen(&task.db).await {
                Ok(s) => s,
                Err(err) => {
                    task.down(&err);
                    pause = backoff(pause);
                    continue;
                }
            },
        };
        if stale {
            // Barriers numbered so far guard changes committed before now,
            // which this load reads.
            let covered = task.next.load(Ordering::SeqCst);
            match Settings::load(&task.db, &task.env).await {
                Ok(mut fresh) => {
                    let boot = match &*task.snapshot.borrow() {
                        Snapshot::Ready(old) => Some(Arc::clone(old)),
                        Snapshot::Loading | Snapshot::Down => None,
                    };
                    if let Some(boot) = boot {
                        fresh.keep_boot(&boot);
                    }
                    task.snapshot.send_replace(Snapshot::Ready(Arc::new(fresh)));
                    task.pass(covered);
                    stale = false;
                }
                Err(err) => {
                    task.down(&err);
                    sub = Some(current);
                    pause = backoff(pause);
                    continue;
                }
            }
        }
        pause = Duration::ZERO;
        let received = tokio::select! {
            () = task.snapshot.closed() => return,
            m = current.try_recv() => m,
        };
        match received {
            Ok(Some((channel, message))) => {
                stale |= task.on_message(&channel, &message);
                sub = Some(current);
            }
            // Reconnected; what was published meanwhile is lost.
            Ok(None) => {
                stale = true;
                sub = Some(current);
            }
            Err(err) => {
                tracing::warn!(%err, "Settings listener failed; reconnecting");
                stale = true;
                pause = backoff(pause);
            }
        }
    }
}

/// `warmCache`'s `localCache`: rows, then registry keys without one.
fn service(rows: &[(String, String, String)], env: &Env) -> HashMap<String, Value> {
    let mut map: HashMap<String, Value> = rows
        .iter()
        .map(|(k, raw, t)| (k.clone(), deserialize(raw, t)))
        .collect();
    for def in crate::settings_registry::registry().map_or(&[][..], |r| &r.registry) {
        if map.contains_key(&def.key) {
            continue;
        }
        let var = def
            .env_var
            .as_ref()
            .and_then(|v| env.get(v))
            .filter(|v| !v.is_empty());
        let value = match var {
            Some(v) => from_env(v, kind_of(&def.value_type)),
            None => def.default_value(env),
        };
        map.insert(def.key.clone(), value);
    }
    map
}

/// The `warmCache` parse of a registry value type (`json` stays text).
fn kind_of(value_type: &str) -> Kind {
    match value_type {
        "number" => Kind::Number,
        "boolean" => Kind::Boolean,
        "string_array" => Kind::StringArray,
        _ => Kind::String,
    }
}

/// `Number(x)` as a JSON value: `NaN`/`Infinity` are `null`, integral
/// values print as JavaScript integers.
fn js_value(n: Option<f64>) -> Value {
    n.map_or(Value::Null, octipus_models::js::number)
}

/// `SettingsService.deserialize`.
pub(crate) fn deserialize(raw: &str, value_type: &str) -> Value {
    match value_type {
        "number" => js_value(js_number(raw)),
        "boolean" => Value::Bool(raw == "true" || raw == "1"),
        "string_array" => match serde_json::from_str::<Value>(raw) {
            Ok(v @ Value::Array(_)) => octipus_models::js::normalize(v),
            _ => Value::Array(
                raw.split(',')
                    .filter(|s| !s.is_empty())
                    .map(Value::from)
                    .collect(),
            ),
        },
        "json" => serde_json::from_str(raw)
            .map_or_else(|_| Value::from(raw), octipus_models::js::normalize),
        _ => Value::from(raw),
    }
}

/// The environment fallback of `warmCache`.
fn from_env(v: &str, kind: Kind) -> Value {
    match kind {
        Kind::Number => js_value(js_number(v)),
        Kind::Boolean => Value::Bool(v != "false"),
        Kind::StringArray => Value::Array(
            v.split(',')
                .map(crate::pipeline::js_trim)
                .filter(|s| !s.is_empty())
                .map(Value::from)
                .collect(),
        ),
        Kind::String => Value::from(v),
    }
}

/// JS `Number(text)`; `None` is `NaN`.
pub(crate) fn js_number(text: &str) -> Option<f64> {
    octipus_models::js::string_to_number(text)
}

fn number(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

/// JavaScript truthiness of a JSON value.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// String entries of an array setting; Node's consumers skip or stringify
/// others, and none of these keys stores them.
fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn row(k: &str, v: &str, t: &str) -> (String, String, String) {
        (k.to_owned(), v.to_owned(), t.to_owned())
    }

    #[test]
    fn defaults_apply_without_rows_or_env() {
        let s = Settings::resolve(&[], &Env::new());
        assert_eq!(s.cors_origins, ["http://localhost:3001"]);
        assert!(s.audit_shadow);
        assert!(s.trusted_proxies.is_empty());
        assert!((s.rate_limit_max - 600.0).abs() < f64::EPSILON);
        assert!(s.artifacts_host.is_empty());
    }

    /// The spawn tools read `swarm.levelDefaults` from the live snapshot per
    /// spawn (`getLevelDefault` reads config each call), so an event applied
    /// here reaches the next spawn without a restart.
    #[test]
    fn settings_changed_level_defaults_reach_the_next_swarm_config() {
        use octipus_core::swarm::SwarmConfig;
        let mut s = Settings::resolve(&[], &Env::new());
        let before = SwarmConfig::from_settings(&s.service).level_defaults.agent;
        s.apply("swarm.levelDefaults.agent.tokens", &json!(54_321));
        s.apply("swarm.levelDefaults.agent.fanOut", &json!(2));
        let after = SwarmConfig::from_settings(&s.service).level_defaults.agent;
        assert_ne!(before.tokens, 54_321);
        assert_eq!(after.tokens, 54_321);
        assert_eq!(after.fan_out, 2);
    }

    #[test]
    fn malformed_swarm_events_preserve_other_depths_and_prior_snapshots() {
        use octipus_core::swarm::SwarmConfig;
        for value in [json!("54321"), Value::Null, json!(true), json!([])] {
            let mut s = Settings::resolve(&[], &Env::new());
            s.apply("swarm.levelDefaults.agent.tokens", &json!(54_321));
            let before = SwarmConfig::from_settings(&s.service);
            s.apply("swarm.levelDefaults.agent.tokens", &value);
            let after = SwarmConfig::from_settings(&s.service);
            assert_eq!(before.level_defaults.agent.tokens, 54_321);
            assert_eq!(after, SwarmConfig::default(), "invalid event: {value}");
        }
    }

    #[test]
    fn row_beats_env_and_env_beats_default() {
        let e = env(&[
            ("TRUSTED_PROXIES", " 10.0.0.1 , ,127.0.0.1"),
            ("MULTIUSER_AUDIT_SHADOW", "false"),
            ("RATE_LIMIT_MAX", ""),
        ]);
        let s = Settings::resolve(&[], &e);
        assert_eq!(s.trusted_proxies, ["10.0.0.1", "127.0.0.1"]);
        assert!(!s.audit_shadow);
        // An empty variable counts as unset.
        assert!((s.rate_limit_max - 600.0).abs() < f64::EPSILON);

        let rows = [
            row("multiuser.auditShadow", "1", "boolean"),
            row("security.trustedProxies", "[\"::1\"]", "string_array"),
        ];
        let s = Settings::resolve(&rows, &e);
        assert!(s.audit_shadow);
        assert_eq!(s.trusted_proxies, ["::1"]);
    }

    #[test]
    fn stored_values_deserialize_like_node() {
        assert_eq!(
            deserialize("a,,b", "string_array"),
            serde_json::json!(["a", "b"])
        );
        // JavaScript prints `Number(" 7 ")` as `7`, not `7.0`.
        assert_eq!(deserialize(" 7 ", "number").to_string(), "7");
        assert_eq!(deserialize("[1.0]", "json").to_string(), "[1]");
        assert_eq!(deserialize("x", "number"), Value::Null);
        assert_eq!(deserialize("yes", "boolean"), Value::Bool(false));
        assert_eq!(
            deserialize("{\"a\":1}", "json"),
            serde_json::json!({"a": 1})
        );
        assert_eq!(deserialize("{oops", "json"), Value::from("{oops"));
        let s = Settings::resolve(&[row("api.rateLimitMax", "abc", "number")], &Env::new());
        assert!(s.rate_limit_max.is_nan());
    }

    #[test]
    fn js_number_matches_number_constructor_for_decimals() {
        assert_eq!(js_number(""), Some(0.0));
        assert_eq!(js_number("  12 "), Some(12.0));
        assert_eq!(js_number("1e3"), Some(1000.0));
        assert_eq!(js_number("12px"), None);
        assert_eq!(js_number(".5"), Some(0.5));
        assert_eq!(js_number("5."), Some(5.0));
        assert_eq!(js_number("."), None);
        assert_eq!(js_number("1e"), None);
        assert_eq!(js_number("inf"), None);
        assert_eq!(js_number("NaN"), None);
    }

    /// Expected values are `Number(text)` in Node 22.
    #[test]
    fn js_number_handles_radix_literals_and_infinity() {
        assert_eq!(js_number("0x1F"), Some(31.0));
        assert_eq!(js_number(" 0XfF\n"), Some(255.0));
        assert_eq!(js_number("0o17"), Some(15.0));
        assert_eq!(js_number("0B101"), Some(5.0));
        assert_eq!(js_number("0x"), None);
        assert_eq!(js_number("0x1G"), None);
        assert_eq!(js_number("-0x10"), None);
        assert_eq!(js_number("+0x10"), None);
        assert_eq!(js_number("0b2"), None);
        assert_eq!(js_number("0x1fffffffffffff"), Some(9_007_199_254_740_991.0));
        assert_eq!(js_number("Infinity"), Some(f64::INFINITY));
        assert_eq!(js_number(" +Infinity "), Some(f64::INFINITY));
        assert_eq!(js_number("-Infinity"), Some(f64::NEG_INFINITY));
        assert_eq!(js_number("infinity"), None);
        assert_eq!(js_number("1e999"), Some(f64::INFINITY));
        assert_eq!(js_number("-1e999"), Some(f64::NEG_INFINITY));
        assert_eq!(js_number("1e-999"), Some(0.0));
    }

    #[test]
    fn stored_and_env_numbers_keep_infinity_and_radix_values() {
        let s = Settings::resolve(
            &[row("api.rateLimitMax", "Infinity", "number")],
            &Env::new(),
        );
        assert_eq!(s.rate_limit_max.to_bits(), f64::INFINITY.to_bits());
        let s = Settings::resolve(&[row("api.rateLimitMax", "0x20", "number")], &Env::new());
        assert!((s.rate_limit_max - 32.0).abs() < f64::EPSILON);
        let s = Settings::resolve(&[], &env(&[("RATE_LIMIT_MAX", "0b1010")]));
        assert!((s.rate_limit_max - 10.0).abs() < f64::EPSILON);
        let s = Settings::resolve(&[], &env(&[("SESSION_MAX_AGE", "-Infinity")]));
        assert_eq!(s.session_max_age_ms.to_bits(), f64::NEG_INFINITY.to_bits());
        // A non-number row type deserializes first (`json` → JSON.parse).
        let s = Settings::resolve(&[row("api.rateLimitMax", "12", "json")], &Env::new());
        assert!((s.rate_limit_max - 12.0).abs() < f64::EPSILON);
        let s = Settings::resolve(&[row("api.rateLimitMax", "12", "string")], &Env::new());
        assert!(s.rate_limit_max.is_nan());
    }

    #[test]
    fn js_number_preserves_zero_sign_and_rejects_malformed_radix_literals() {
        // Number(text) boundaries, including ECMAScript-only trim characters.
        for raw in ["-0", "-0.0", "-1e-999", "\u{feff}-0\u{2029}"] {
            assert_eq!(
                js_number(raw).unwrap().to_bits(),
                (-0.0_f64).to_bits(),
                "{raw:?}"
            );
        }
        for (raw, expected) in [
            ("0o377", 255.0_f64),
            ("0B11111111", 255.0),
            ("\u{a0}0xFF\u{feff}", 255.0),
            ("0x20000000000000", 9_007_199_254_740_992.0),
            ("5e-324", f64::from_bits(1)),
        ] {
            assert_eq!(
                js_number(raw).unwrap().to_bits(),
                expected.to_bits(),
                "{raw:?}"
            );
        }
        for raw in [
            "0o",
            "0b",
            "0o8",
            "0b102",
            "+0o7",
            "-0b1",
            "0x1p2",
            "0x1_0",
            "1_000",
            "1 2",
            "Infinityx",
            "\u{200b}1",
            "1\0",
        ] {
            assert_eq!(js_number(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn empty_string_row_falls_back_to_the_variable_like_runtime_loader() {
        let e = env(&[("ARTIFACTS_HOST", "art.example")]);
        let s = Settings::resolve(&[row("artifacts.host", "", "string")], &e);
        assert_eq!(s.artifacts_host, "art.example");
        let s = Settings::resolve(&[row("artifacts.host", "", "string")], &Env::new());
        assert!(s.artifacts_host.is_empty());
    }

    #[test]
    fn events_change_live_keys_and_leave_boot_keys() {
        let boot = Settings::resolve(&[], &Env::new());
        let mut s = boot.clone();
        s.apply("api.rateLimitMax", &serde_json::json!(7));
        s.apply("multiuser.auditShadow", &Value::Bool(false));
        s.apply("modules.enabled", &serde_json::json!(["calendar"]));
        s.apply(
            "security.trustedProxies",
            &serde_json::json!(["10.0.0.0/8"]),
        );
        s.apply("artifacts.host", &Value::from("a.example"));
        s.apply(
            "api.corsOrigins",
            &serde_json::json!(["http://new.example"]),
        );
        s.apply("security.sessionMaxAge", &serde_json::json!(1));
        s.apply("security.mobileSessionMaxAge", &serde_json::json!(1));
        s.apply("unknown.key", &serde_json::json!(1));
        assert!((s.rate_limit_max - 7.0).abs() < f64::EPSILON);
        assert!(!s.audit_shadow);
        assert_eq!(s.modules_enabled, ["calendar"]);
        assert_eq!(s.trusted_proxies, ["10.0.0.0/8"]);
        assert_eq!(s.artifacts_host, "a.example");
        assert_eq!(s.cors_origins, boot.cors_origins);
        assert_eq!(
            s.session_max_age_ms.to_bits(),
            boot.session_max_age_ms.to_bits()
        );
        assert_eq!(
            s.mobile_session_max_age_ms.to_bits(),
            boot.mobile_session_max_age_ms.to_bits()
        );
        // JSON.stringify(NaN) is null: an unlimited cap, as in Node.
        s.apply("api.rateLimitMax", &Value::Null);
        assert!(s.rate_limit_max.is_nan());

        // A reload keeps what boot fixed.
        let mut fresh = Settings::resolve(
            &[row(
                "api.corsOrigins",
                "[\"http://new.example\"]",
                "string_array",
            )],
            &Env::new(),
        );
        fresh.keep_boot(&boot);
        assert_eq!(fresh.cors_origins, boot.cors_origins);
    }

    fn task() -> (Task, watch::Receiver<Snapshot>, watch::Receiver<u64>) {
        let (snapshot, snapshot_rx) = watch::channel(Snapshot::Loading);
        let (seen, seen_rx) = watch::channel(0);
        let db = sqlx::PgPool::connect_lazy("postgres://x@127.0.0.1:1/x").unwrap();
        let task = Task {
            db,
            env: Env::new(),
            snapshot,
            seen,
            next: Arc::new(AtomicU64::new(0)),
            nonce: "me".into(),
        };
        (task, snapshot_rx, seen_rx)
    }

    #[tokio::test]
    async fn outage_marks_only_a_missing_snapshot_down_and_events_need_a_snapshot() {
        let (task, rx, seen) = task();
        let settings = pubsub::channel_identifier(CHANNEL);
        let barrier = pubsub::channel_identifier(BARRIER);
        let event = serde_json::json!({ "key": "api.rateLimitMax", "value": 5 });
        // Before a snapshot an event has nothing to change (the load reads it).
        task.on_message(&settings, &event);
        assert!(matches!(*rx.borrow(), Snapshot::Loading));
        task.down(&sqlx::Error::PoolTimedOut);
        assert!(matches!(*rx.borrow(), Snapshot::Down));

        task.snapshot
            .send_replace(Snapshot::Ready(Arc::new(Settings::resolve(
                &[],
                &Env::new(),
            ))));
        task.down(&sqlx::Error::PoolTimedOut);
        task.on_message(&settings, &event);
        task.on_message(&settings, &serde_json::json!({ "key": "", "value": 1 }));
        task.on_message(&settings, &serde_json::json!({ "value": 1 }));
        // A secret's invalidation carries no value: reload, change nothing.
        assert!(task.on_message(
            &settings,
            &serde_json::json!({ "key": "api.rateLimitMax", "updatedBy": "system" })
        ));
        let Snapshot::Ready(s) = &*rx.borrow() else {
            panic!("a served snapshot survives an outage");
        };
        assert!((s.rate_limit_max - 5.0).abs() < f64::EPSILON);

        // Barriers: only this front's, never backwards.
        task.on_message(&barrier, &serde_json::json!({ "nonce": "other", "seq": 9 }));
        assert_eq!(*seen.borrow(), 0);
        task.on_message(&barrier, &serde_json::json!({ "nonce": "me", "seq": 3 }));
        task.on_message(&barrier, &serde_json::json!({ "nonce": "me", "seq": 2 }));
        assert_eq!(*seen.borrow(), 3);
    }

    #[tokio::test]
    async fn unreachable_database_answers_none_instead_of_waiting_forever() {
        let db = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(300))
            .connect_lazy("postgres://x@127.0.0.1:1/x")
            .unwrap();
        let live = Live::new(db, Env::new());
        assert!(live.current().await.is_none());
        // Not Ready: settling is a no-op, not a two-second wait.
        let started = std::time::Instant::now();
        live.settle().await;
        assert!(started.elapsed() < SETTLE_WAIT);
    }

    /// Review 8474cc6c: a database that accepts but never answers stalls pool
    /// acquisition and publication; the barrier still ends at `SETTLE_WAIT`.
    #[tokio::test]
    async fn stalled_publication_is_bounded_by_the_settle_deadline() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = silent.local_addr().unwrap().port();
        let hold = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = silent.accept().await {
                held.push(sock);
            }
        });
        let db = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(30))
            .connect_lazy(&format!("postgres://x@127.0.0.1:{port}/x"))
            .unwrap();
        let live = Live::new(db, Env::new());
        // A served snapshot without a listener task: only the barrier runs.
        let (_snapshot_tx, snapshot) = watch::channel(Snapshot::Ready(Arc::new(
            Settings::resolve(&[], &Env::new()),
        )));
        let (_seen_tx, seen) = watch::channel(0);
        assert!(live.feed.set(Feed { snapshot, seen }).is_ok());
        let started = std::time::Instant::now();
        live.settle().await;
        let took = started.elapsed();
        hold.abort();
        assert!(took >= SETTLE_WAIT, "{took:?}");
        assert!(took < SETTLE_WAIT + Duration::from_secs(1), "{took:?}");
    }
}
