//! The gateway socket layer (`/gateway`, `/ws/browser-bridge`) over the Rust
//! event [`Hub`]: Node's `ConnectionManager`
//! (src/core/gateway/connection-manager.ts), the socket half of `GatewayHub`
//! (hub.ts: routing, subscriptions, `permission.pending` hydration, per-user
//! fan-out, resource delivery), `resource-access.ts`, `rate-limiter.ts`,
//! `user-change-marks.ts`, `gateway-ws.ts` and `websocket.ts`.
//!
//! Native since the joint cutover (c9764a53): [`CUTOVER_GROUPS`] names them
//! and `native-routes.json` lists them.
//! The c2s handlers (`chat.send`, rooms, documents, …) are a
//! [`MessageHandler`] the message-handler item installs; without one a
//! message gets Node's `NO_HANDLER` answer.

mod backend;
mod bridge;
mod connections;
pub mod handlers;
pub mod protocol;
mod rate_limiter;
mod routing;
mod ws;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use octipus_agent::hub::Hub;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::AbortHandle;

pub use backend::{AuthUser, GatewayBackend, PgBackend};
pub use bridge::{BrowserBridge, DEFAULT_COMMAND_TIMEOUT};
pub(crate) use ws::{bridge_socket, gateway_socket};

/// The route groups the joint cutover (c9764a53) moved from Node to this
/// front, served by default (`gateway` = `/gateway`, `ws` =
/// `/ws/browser-bridge`). Tests narrow them with `AppState::with_dark_groups`.
pub const CUTOVER_GROUPS: &[&str] = &[
    "gateway",
    "ws",
    "voice",
    "spaces",
    "rooms",
    "artifacts",
    "a",
    "__artifacts__",
    "pipelines",
    "agents",
    "chat",
    "swarm",
    "roles",
    "tools",
    "topics",
    "sessions",
    "notes",
    "tasks",
    "admin",
    "scim",
    "skills",
    "saml",
];

/// A boxed future (the backend and handler traits are object safe).
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What goes out on a socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outbound {
    Text(String),
    Close(u16, String),
}

/// `ConnectionContext` (protocol.ts) of an authenticated connection.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionContext {
    pub connection_id: String,
    pub user_id: String,
    pub session_id: Option<String>,
    pub client_type: String,
    pub ip: String,
    pub connected_at: i64,
    pub last_activity_at: i64,
    /// Event type patterns (`*`, `chat.*`, `chat.delta`), insertion ordered.
    pub event_subscriptions: Vec<String>,
    /// Resources granted by `subscribe` (`artifact:<id>`, `chat:inbox`, …).
    pub resources: HashSet<String>,
    /// Set for an `artifact_token` viewer: the one artifact it may follow.
    pub artifact_id: Option<String>,
    pub workspace_id: Option<String>,
    pub scopes: Vec<String>,
    /// The session this connection put into voice mode (`voice.set`).
    pub voice_session_id: Option<String>,
    /// Events held while the `permission.pending` snapshot is read.
    pub hydration_queue: Option<Vec<Value>>,
    pub is_admin: bool,
    pub client_version: Option<String>,
    /// `metadata` keys the handlers add (federation, …).
    pub metadata: serde_json::Map<String, Value>,
}

/// Reads a user's pending permission requests and approvals:
/// `{ requests, approvals }` of `permission.pending`.
pub type PendingSnapshotProvider =
    Arc<dyn Fn(String) -> BoxFut<'static, Result<Value, String>> + Send + Sync>;

/// The c2s handler of every message type the hub does not answer itself
/// (`ping`, `subscribe`, `unsubscribe`). `handle` runs the synchronous part
/// now, in frame order; a returned future is spawned (Node calls the handler
/// without awaiting it). An `Err` is answered with `INTERNAL_ERROR`.
pub trait MessageHandler: Send + Sync {
    fn handle(
        &self,
        gateway: &Arc<Gateway>,
        connection_id: &str,
        context: &ConnectionContext,
        message: Value,
    ) -> Option<BoxFut<'static, Result<(), String>>>;
}

/// Limits of the socket layer.
#[derive(Clone)]
pub struct GatewayConfig {
    /// Connections per address that have not authenticated yet.
    pub max_pre_auth: usize,
    /// `AUTH_TIMEOUT_MS`.
    pub auth_timeout: Duration,
    /// `gateway.maxFrameBytes`, told to clients in `auth_ok`.
    pub max_frame_bytes: Option<usize>,
    /// `Date.now()`.
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            max_pre_auth: 20,
            auth_timeout: Duration::from_secs(5),
            max_frame_bytes: None,
            clock: Arc::new(|| chrono::Utc::now().timestamp_millis()),
        }
    }
}

/// `MAX_VIEWERS_PER_ARTIFACT`.
pub const MAX_VIEWERS_PER_ARTIFACT: usize = 50;
/// `USER_CHANGED_CLOSE_CODE`: reconnect to pick up the account's new rights.
pub const USER_CHANGED_CLOSE_CODE: u16 = 4004;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnState {
    Authenticating,
    Active,
    Draining,
}

struct Conn {
    /// Open order: Node's `connections` Map iterates in insertion order.
    seq: u64,
    tx: UnboundedSender<Outbound>,
    /// `readyState === OPEN`: false once a close went out.
    open: bool,
    ip: String,
    state: ConnState,
    context: Option<ConnectionContext>,
    auth_timer: Option<AbortHandle>,
    expiry_timer: Option<AbortHandle>,
    workspace_hint: Option<String>,
    artifact_viewer_only: bool,
}

impl Conn {
    fn send(&self, frame: &str) {
        if self.open {
            // A send to a socket whose task ended is a no-op (Node: try/catch).
            let _ = self.tx.send(Outbound::Text(frame.to_owned()));
        }
    }

    fn close(&mut self, code: u16, reason: &str) {
        if self.open {
            self.open = false;
            let _ = self.tx.send(Outbound::Close(code, reason.to_owned()));
        }
    }

    fn abort_timers(&mut self) {
        for timer in [self.auth_timer.take(), self.expiry_timer.take()]
            .into_iter()
            .flatten()
        {
            timer.abort();
        }
    }
}

#[derive(Default)]
struct Registry {
    conns: HashMap<String, Conn>,
    /// User id → connection ids, in insertion order.
    by_user: HashMap<String, Vec<String>>,
    pre_auth_by_ip: HashMap<String, usize>,
    /// Next `Conn::seq`.
    next_seq: u64,
}

/// `user-change-marks.ts`: a process-wide counter of account changes, so a
/// connection that authenticated across a deactivation is closed.
#[derive(Default)]
pub struct UserChanges(Mutex<(u64, HashMap<String, u64>)>);

impl UserChanges {
    #[must_use]
    pub fn mark(&self) -> u64 {
        lock(&self.0).0
    }

    pub fn mark_user_changed(&self, user_id: &str) {
        let mut g = lock(&self.0);
        g.0 += 1;
        let n = g.0;
        g.1.insert(user_id.to_owned(), n);
    }

    #[must_use]
    pub fn changed_since(&self, user_id: &str, mark: u64) -> bool {
        lock(&self.0).1.get(user_id).copied().unwrap_or(0) > mark
    }
}

/// The socket layer: connections, auth, rate limits, routing and fan-out.
pub struct Gateway {
    registry: Mutex<Registry>,
    limiter: Mutex<rate_limiter::RateLimiter>,
    backend: Arc<dyn GatewayBackend>,
    handler: Mutex<Option<Arc<dyn MessageHandler>>>,
    snapshot: Mutex<Option<PendingSnapshotProvider>>,
    #[allow(clippy::type_complexity)]
    closed_handler: Mutex<Option<Arc<dyn Fn(&ConnectionContext) + Send + Sync>>>,
    hub: Arc<Hub>,
    bus_token: Mutex<Option<u64>>,
    changes: Arc<UserChanges>,
    config: GatewayConfig,
    /// `gateway.maxFrameBytes` as read once from the saved settings; wins
    /// over `config.max_frame_bytes` (see [`Gateway::fix_max_frame_bytes`]).
    frame_limit: OnceLock<usize>,
    me: Weak<Gateway>,
}

impl std::fmt::Debug for Gateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gateway").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every update under these locks is a single insert/remove.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Gateway {
    /// A gateway fanning `hub`'s user events out to its sockets.
    #[must_use]
    pub fn new(
        hub: Arc<Hub>,
        backend: Arc<dyn GatewayBackend>,
        config: GatewayConfig,
    ) -> Arc<Self> {
        Self::with_changes(hub, backend, config, Arc::default())
    }

    /// [`Self::new`] sharing the process's account-change marks.
    #[must_use]
    pub fn with_changes(
        hub: Arc<Hub>,
        backend: Arc<dyn GatewayBackend>,
        config: GatewayConfig,
        changes: Arc<UserChanges>,
    ) -> Arc<Self> {
        let gw = Arc::new_cyclic(|me: &Weak<Self>| Self {
            registry: Mutex::default(),
            limiter: Mutex::default(),
            backend,
            handler: Mutex::new(None),
            snapshot: Mutex::new(None),
            closed_handler: Mutex::new(None),
            hub,
            bus_token: Mutex::new(None),
            changes,
            config,
            frame_limit: OnceLock::new(),
            me: me.clone(),
        });
        let weak = Arc::downgrade(&gw);
        let token = gw.hub.bus().subscribe(
            "*",
            Arc::new(move |event| {
                if let Some(gw) = weak.upgrade() {
                    gw.fan_out(event);
                }
            }),
        );
        *lock(&gw.bus_token) = Some(token);
        gw.start_sweep();
        gw
    }

    /// The hub this gateway delivers.
    #[must_use]
    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// `gateway.maxFrameBytes`, when configured.
    #[must_use]
    pub fn max_frame_bytes(&self) -> Option<usize> {
        self.frame_limit
            .get()
            .copied()
            .or(self.config.max_frame_bytes)
    }

    /// Fix the frame limit for the process: Node reads `gateway.maxFrameBytes`
    /// once at start (src/api/gateway-ws.ts, "restart to apply"). The first
    /// value wins; later calls return it unchanged.
    pub fn fix_max_frame_bytes(&self, max: usize) -> usize {
        *self.frame_limit.get_or_init(|| max)
    }

    #[must_use]
    pub fn user_changes(&self) -> &Arc<UserChanges> {
        &self.changes
    }

    pub fn set_message_handler(&self, handler: Arc<dyn MessageHandler>) {
        *lock(&self.handler) = Some(handler);
    }

    pub fn set_pending_snapshot_provider(&self, provider: PendingSnapshotProvider) {
        *lock(&self.snapshot) = Some(provider);
    }

    pub fn set_connection_closed_handler(
        &self,
        handler: Arc<dyn Fn(&ConnectionContext) + Send + Sync>,
    ) {
        *lock(&self.closed_handler) = Some(handler);
    }

    fn now(&self) -> i64 {
        (self.config.clock)()
    }

    /// The limiter's 5-minute sweep, for as long as the gateway lives.
    fn start_sweep(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.me.clone();
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_mins(5));
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(gw) = me.upgrade() else { return };
                let now = gw.now();
                lock(&gw.limiter).sweep(now);
            }
        });
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if let Some(token) = lock(&self.bus_token).take() {
            self.hub.bus().unsubscribe(token);
        }
    }
}

/// `new Date().toISOString()` of `ms`.
fn iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `Intl.DateTimeFormat().resolvedOptions().timeZone`: `TZ`, else the zone
/// `/etc/localtime` links to, else `UTC`.
/// Node's boot checks on the saved limits: `gateway.maxFrameBytes` is an
/// integer from 16 KiB to 64 MiB and `spaces.noteMaxBytes` one from 1 KiB to
/// 32 MiB (config schema), and a full `doc.sync` of the largest note fits one
/// frame (`assertDocLimits`). Absent values take their defaults.
pub(crate) fn checked_frame_limit(
    max_frame: Option<&Value>,
    note_max: Option<&Value>,
) -> Result<usize, String> {
    let cap = schema_int(
        max_frame,
        "gateway.maxFrameBytes",
        262_144,
        16_384,
        64 << 20,
    )?;
    let note = schema_int(note_max, "spaces.noteMaxBytes", 114_688, 1_024, 32 << 20)?;
    if note * 2 > cap {
        return Err(format!(
            "spaces.noteMaxBytes ({note}) must be at most half of gateway.maxFrameBytes ({cap}): a full doc.sync carries the note base64-encoded with Yjs overhead in one frame"
        ));
    }
    usize::try_from(cap).map_err(|e| e.to_string())
}

/// `z.number().int().min(min).max(max).default(default)` of one setting.
fn schema_int(
    v: Option<&Value>,
    key: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    let Some(v) = v else { return Ok(default) };
    v.as_u64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.fract() == 0.0 && *f >= 0.0)
                // Whole and non-negative; a huge value saturates and fails the range.
                .map(|f| {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let n = f as u64;
                    n
                })
        })
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("{key} ({v}) must be an integer from {min} to {max}"))
}

pub(crate) fn server_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if !tz.is_empty() {
            return tz.to_owned();
        }
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| {
            let p = p.to_string_lossy().into_owned();
            p.split_once("zoneinfo/").map(|(_, zone)| zone.to_owned())
        })
        .unwrap_or_else(|| "UTC".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_frame_limit_keeps_the_first_resolved_value() {
        let state = Arc::new(
            crate::AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None).unwrap(),
        );
        let gateway = Gateway::new(
            Hub::new(octipus_agent::hub::DEFAULT_MAX_SESSIONS),
            Arc::new(PgBackend::new(&state)),
            GatewayConfig {
                max_frame_bytes: Some(262_144),
                ..GatewayConfig::default()
            },
        );

        assert_eq!(gateway.max_frame_bytes(), Some(262_144));
        assert_eq!(gateway.fix_max_frame_bytes(245_760), 245_760);
        assert_eq!(gateway.fix_max_frame_bytes(196_608), 245_760);
        assert_eq!(gateway.max_frame_bytes(), Some(245_760));
    }

    #[test]
    fn frame_limit_is_checked_as_node_checks_it_at_boot() {
        let n = |v: f64| Some(serde_json::json!(v));
        let i = |v: u64| Some(serde_json::json!(v));
        assert_eq!(checked_frame_limit(None, None), Ok(262_144));
        assert_eq!(
            checked_frame_limit(i(16_384).as_ref(), i(8_192).as_ref()),
            Ok(16_384)
        );
        assert_eq!(
            checked_frame_limit(i(67_108_864).as_ref(), None),
            Ok(67_108_864)
        );
        for bad in [
            i(16_383),
            i(67_108_865),
            i(0),
            n(245_760.5),
            Some(serde_json::json!("x")),
        ] {
            let err = checked_frame_limit(bad.as_ref(), None).unwrap_err();
            assert!(err.starts_with("gateway.maxFrameBytes ("), "{err}");
        }
        // The note must fit half a frame, at the boundary too.
        assert_eq!(
            checked_frame_limit(i(262_144).as_ref(), i(131_072).as_ref()),
            Ok(262_144)
        );
        let err = checked_frame_limit(None, i(131_073).as_ref()).unwrap_err();
        assert!(err.starts_with("spaces.noteMaxBytes (131073) must be at most half of gateway.maxFrameBytes (262144)"), "{err}");
        // The note size is schema-checked first, as zod does before boot.
        assert_eq!(checked_frame_limit(None, i(1_024).as_ref()), Ok(262_144));
        for bad in [
            i(1_023),
            i(0),
            n(-1.0),
            n(2_048.5),
            i(33_554_433),
            Some(serde_json::json!("x")),
        ] {
            let err = checked_frame_limit(None, bad.as_ref()).unwrap_err();
            assert!(err.starts_with("spaces.noteMaxBytes ("), "{err}");
            assert!(
                err.ends_with("must be an integer from 1024 to 33554432"),
                "{err}"
            );
        }
    }

    #[test]
    fn frame_limit_accounts_for_the_default_note_size() {
        let minimum = serde_json::json!(229_376);
        assert_eq!(checked_frame_limit(Some(&minimum), None), Ok(229_376));
        let below = serde_json::json!(229_375);
        let err = checked_frame_limit(Some(&below), None).unwrap_err();
        assert!(err.starts_with("spaces.noteMaxBytes (114688) must be at most half of gateway.maxFrameBytes (229375)"), "{err}");
    }

    #[test]
    fn user_changes_compare_against_a_mark() {
        let c = UserChanges::default();
        let mark = c.mark();
        assert!(!c.changed_since("u", mark));
        c.mark_user_changed("u");
        assert!(c.changed_since("u", mark));
        assert!(!c.changed_since("u", c.mark()));
        assert!(!c.changed_since("v", mark));
    }
}
