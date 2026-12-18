//! The visitor side of spaces across installs, for this process's gateway
//! connections (src/core/federation/visitor-ops.ts, "Browser connections"
//! and "Host events and link state"): `remote.frame` is forwarded to the
//! host as `gateway.frame` over this process's own link ([`link`]), host
//! events come back as `remote.event` to the connection that sent them, link
//! changes as `remote.link`, and a closed connection sends `conn.close`.
//!
//! The REST pointer list and refresh use the same visitor as the gateway.
//!
//! Deviation while both processes run: a host keeps one inbound link per
//! visiting install (host-server.ts, "replaced by a newer link"), so this
//! process's link and Node's (REST, agents) replace each other when both
//! are used; the replaced side redials if it is retained. Ends with the
//! cutover of `/api/remote-spaces/**`.

pub(crate) mod admin;
pub(crate) mod host_links;
mod host_ops;
mod host_virtual;
pub(crate) mod link;
mod remote_listener;
mod remote_post;
pub(crate) mod remote_spaces;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::AppState;
use link::{CLOSE_FORBIDDEN, DialOptions, Identity, LinkEvent, Pool, PoolHost};

/// `GATEWAY_FRAME_ALLOWLIST`.
const ALLOWLIST: [&str; 11] = [
    "room.subscribe",
    "room.unsubscribe",
    "room.post",
    "room.typing",
    "room.read",
    "space.subscribe",
    "doc.join",
    "doc.update",
    "doc.awareness",
    "doc.leave",
    "ping",
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one connection opened on one host (`HostUse`).
struct HostUse {
    handle: String,
    /// The pool's retain, released when the connection closes.
    release: Option<Box<dyn FnOnce() + Send>>,
    /// Pointer rows the connection used there.
    spaces: Vec<String>,
    /// The last pointer row it used: events naming nothing else go to it.
    last: String,
    rooms: HashMap<String, String>,
    notes: HashMap<String, String>,
    space_subs: Vec<(String, String)>,
    /// Host space ids whose `space.subscribe` reached the host: only these
    /// are re-issued when the link comes back.
    delivered: HashSet<String>,
    /// The connection heard `remote.link down` and not yet `up`.
    told_down: bool,
}

struct Tracked {
    hosts: HashMap<String, HostUse>,
}

/// A live pointer row (`remote_spaces`).
struct Row {
    id: String,
    host: String,
    url: String,
    space_id: String,
    handle: String,
}

pub(crate) struct Visitor {
    state: Weak<AppState>,
    pool: Arc<Pool>,
    /// Browser connection id → what it opened on other installs.
    tracked: Mutex<HashMap<String, Tracked>>,
    post_waiters: Mutex<remote_post::Waiters>,
    listeners: remote_listener::Listeners,
    departure_retains: Mutex<HashMap<String, Box<dyn FnOnce() + Send>>>,
}

/// The stored system identity and its vault access counter.
type IdentityRow = (String, String, String, String, i32, Option<String>);

/// The fingerprint this install includes in federated invite links.
pub(crate) async fn instance_id(state: &Arc<AppState>) -> Result<String, String> {
    Ok(state
        .federation_visitor()
        .pool
        .instance_identity()
        .await?
        .instance_id
        .clone())
}

/// The pool's view of this process: mode, identity, dial options.
struct Host {
    state: Weak<AppState>,
    identity: tokio::sync::OnceCell<Arc<Identity>>,
}

impl Host {
    async fn settings(&self) -> Option<Arc<crate::pipeline::settings::Settings>> {
        self.state
            .upgrade()?
            .native
            .as_ref()?
            .settings()
            .current()
            .await
    }
}

/// `federationVisits()`.
pub(crate) fn host_frame_limit(s: &crate::pipeline::settings::Settings) -> usize {
    s.service
        .get("gateway.maxFrameBytes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .unwrap_or(262_144)
}

fn visits(s: &crate::pipeline::settings::Settings) -> bool {
    matches!(
        s.service.get("federation.mode").and_then(Value::as_str),
        Some("visit" | "both")
    )
}

impl PoolHost for Host {
    fn visits(&self) -> BoxFuture<'_, bool> {
        async { self.settings().await.is_some_and(|s| visits(&s)) }.boxed()
    }

    /// Load or create the identity once per process, recording the vault access.
    fn identity(&self) -> BoxFuture<'_, Result<Arc<Identity>, String>> {
        async {
            self.identity
                .get_or_try_init(|| async {
                    let state = self.state.upgrade().ok_or("front shut down")?;
                    let native = state.native.as_ref().ok_or("no database")?;
                    let keys = native.vault_keys().await.map_err(|e| e.to_string())?;
                    let mut tx = native.db.begin().await.map_err(|err| err.to_string())?;
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('vault:system:federation.identity'))")
                        .execute(&mut *tx).await.map_err(|err| err.to_string())?;
                    let row: Option<IdentityRow> = sqlx::query_as(
                        "SELECT id::text, encrypted_value, encryption_iv, encryption_auth_tag,
                                key_version, access_count
                         FROM vault WHERE name = 'federation.identity' AND user_id = 'system'
                           AND scope = 'system' AND is_active LIMIT 1",
                    )
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
                    let key_row = octipus_security::vault::VaultKeyRow {
                        scope: "system",
                        user_id: "system",
                        workspace_id: None,
                    };
                    let (id, identity, count) = if let Some((id, value, iv, tag, version, count)) = row {
                        let plain = keys
                            .decrypt_row(
                                key_row,
                                &octipus_security::vault::VaultCiphertext {
                                    encrypted_value: value,
                                    encryption_iv: iv,
                                    encryption_auth_tag: tag,
                                    key_version: version,
                                },
                            )
                            .map_err(|e| e.to_string())?;
                        (id, Identity::from_pem(&plain.plaintext)?, count)
                    } else {
                        let pem = Identity::generate_pem()?;
                        let identity = Identity::from_pem(pem.expose())?;
                        let encrypted = keys.encrypt_for_row(
                            key_row, pem.expose(),
                        ).map_err(|err| err.to_string())?;
                        let id: String = sqlx::query_scalar(
                            "INSERT INTO vault (user_id, name, scope, credential_type, encrypted_value,
                                encryption_iv, encryption_auth_tag, key_version, description, tags)
                             VALUES ('system','federation.identity','system','certificate',$1,$2,$3,$4,
                                 'Federation identity of this install (Ed25519). Peers pin it: never edit or delete.',
                                 ARRAY['system','federation'])
                             RETURNING id::text"
                        )
                        .bind(encrypted.encrypted_value).bind(encrypted.encryption_iv)
                        .bind(encrypted.encryption_auth_tag).bind(encrypted.key_version)
                        .fetch_one(&mut *tx).await.map_err(|err| err.to_string())?;
                        sqlx::query(
                            "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
                             VALUES ('system', 'credential_created', 'credential', $1,
                                '{\"name\":\"federation.identity\",\"credentialType\":\"certificate\",\"scope\":\"system\"}'::jsonb)"
                        ).bind(&id).execute(&mut *tx).await.map_err(|err| err.to_string())?;
                        (id, identity, None)
                    };
                    let count = count.as_deref().filter(|c| !c.is_empty()).unwrap_or("0");
                    let next = octipus_models::js::number_to_string(
                        octipus_models::js::parse_int(count).unwrap_or(f64::NAN) + 1.0,
                    );
                    sqlx::query(
                        "UPDATE vault SET access_count = $2,
                            last_accessed_at = date_trunc('milliseconds', clock_timestamp())
                         WHERE id = $1::uuid",
                    )
                    .bind(&id)
                    .bind(next)
                    .execute(&mut *tx)
                    .await
                    .map_err(|err| err.to_string())?;
                    sqlx::query(
                        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
                         VALUES ('system', 'credential_accessed', 'credential', $1, '{}'::jsonb)",
                    )
                    .bind(&id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|err| err.to_string())?;
                    tx.commit().await.map_err(|err| err.to_string())?;
                    Ok(Arc::new(identity))
                })
                .await
                .cloned()
        }
        .boxed()
    }

    fn options(&self) -> BoxFuture<'_, DialOptions> {
        async {
            let s = self.settings().await;
            let get = |k: &str| s.as_ref().and_then(|s| s.service.get(k).cloned());
            let lan = get("federation.lanCidrs")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let max = get("gateway.maxFrameBytes")
                .and_then(|v| v.as_f64())
                .filter(|n| *n > 0.0)
                .map_or(262_144, |n| n as usize);
            let beat = get("federation.heartbeatSeconds")
                .and_then(|v| v.as_f64())
                .filter(|n| *n > 0.0)
                .unwrap_or(15.0);
            DialOptions {
                lan,
                max_frame_bytes: max,
                heartbeat: Duration::from_secs_f64(beat),
            }
        }
        .boxed()
    }
}

impl Visitor {
    /// The visitor side of `state`, following `federation.mode`: visiting
    /// off closes every link, on again redials what is retained.
    pub(crate) fn new(state: Weak<AppState>) -> Arc<Self> {
        let me = Arc::new_cyclic(|me: &Weak<Self>| {
            let (on_state, on_event) = (me.clone(), me.clone());
            Self {
                state: state.clone(),
                pool: Pool::new(
                    Box::new(Host {
                        state: state.clone(),
                        identity: tokio::sync::OnceCell::new(),
                    }),
                    Arc::new(move |host: &str, up: bool| {
                        if let Some(v) = on_state.upgrade() {
                            v.on_link_state(host, up);
                        }
                    }),
                    Arc::new(move |host: &str, e: LinkEvent| {
                        if let Some(v) = on_event.upgrade() {
                            v.on_host_event(host, &e);
                        }
                    }),
                ),
                tracked: Mutex::new(HashMap::new()),
                post_waiters: Mutex::new(HashMap::new()),
                listeners: remote_listener::Listeners::default(),
                departure_retains: Mutex::new(HashMap::new()),
            }
        });
        let listeners = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(remote_listener::TICK);
            loop {
                tick.tick().await;
                let Some(state) = listeners.upgrade() else {
                    break;
                };
                if let Err(err) = remote_listener::refresh(&state).await {
                    tracing::warn!(%err, "Could not refresh remote agent room subscriptions");
                }
            }
        });
        let weak = Arc::downgrade(&me);
        tokio::spawn(async move {
            let Some(native_state) = state.upgrade() else {
                return;
            };
            let Some(native) = native_state.native.as_ref() else {
                return;
            };
            let mut changes = native.settings().changes();
            let mut was = native
                .settings()
                .current()
                .await
                .is_some_and(|s| visits(&s));
            if was && let Err(err) = remote_spaces::membership::load_departures(&native_state).await
            {
                tracing::warn!(%err, "Could not load pending federation leaves");
            }
            drop(native_state);
            while changes.changed().await {
                let (Some(v), Some(st)) = (weak.upgrade(), state.upgrade()) else {
                    return;
                };
                let Some(native) = st.native.as_ref() else {
                    return;
                };
                let current = native.settings().current().await;
                let now = current.as_ref().is_some_and(|s| visits(s));
                let hosting = current.as_ref().is_some_and(|s| {
                    matches!(
                        s.service.get("federation.mode").and_then(Value::as_str),
                        Some("host" | "both")
                    )
                });
                if !hosting {
                    st.federation_host
                        .close_all(CLOSE_FORBIDDEN, "federation off");
                }
                if was && !now {
                    v.pool.close_all(CLOSE_FORBIDDEN, "federation off");
                    for (_, release) in std::mem::take(&mut *lock(&v.departure_retains)) {
                        release();
                    }
                } else if !was && now {
                    v.pool.resume();
                    if let Err(err) = remote_spaces::membership::load_departures(&st).await {
                        tracing::warn!(%err, "Could not load pending federation leaves");
                    }
                }
                was = now;
            }
        });
        me
    }

    pub(crate) fn link_up(&self, host: &str) -> bool {
        self.pool.is_up(host)
    }

    pub(crate) async fn read_space(
        &self,
        host: &str,
        url: &str,
        space_id: &str,
        handle: &str,
        operation: &str,
    ) -> Result<Value, link::LinkError> {
        self.forward_space(host, url, space_id, handle, operation, json!({}))
            .await
    }

    pub(crate) async fn forward_space(
        &self,
        host: &str,
        url: &str,
        space_id: &str,
        handle: &str,
        operation: &str,
        mut fields: Value,
    ) -> Result<Value, link::LinkError> {
        let map = fields.as_object_mut().ok_or_else(|| {
            link::LinkError::new("bad_request", "Expected an object for the peer request")
        })?;
        map.insert("spaceId".into(), json!(space_id));
        self.pool
            .request_without_connection(host, url, operation, fields, handle)
            .await
    }

    fn forget_space(&self, id: &str) {
        for tracked in lock(&self.tracked).values_mut() {
            for usage in tracked.hosts.values_mut() {
                usage.spaces.retain(|row| row != id);
            }
        }
    }

    fn retain_departures(&self, host: &str, url: Option<&str>) {
        let mut retains = lock(&self.departure_retains);
        match url {
            Some(url) => {
                retains
                    .entry(host.to_owned())
                    .or_insert_with(|| Box::new(self.pool.retain(host, url)));
            }
            None => {
                if let Some(release) = retains.remove(host) {
                    release();
                }
            }
        }
    }

    fn send(&self, connection: &str, msg: &Value) {
        if let Some(gw) = self.state.upgrade().and_then(|s| s.gateway().cloned()) {
            gw.send_to_connection(connection, msg);
        }
    }

    /// `handleRemoteFrame`: the pointer row must be the connection user's
    /// own; the frame goes as `gateway.frame` with this connection as
    /// `conn`. A refusal comes back as a `remote.event` carrying an `error`.
    pub(crate) async fn remote_frame(
        &self,
        connection: &str,
        user: &str,
        visiting: bool,
        m: &Value,
    ) -> Result<(), String> {
        let remote = m["remoteSpaceId"].as_str().unwrap_or_default();
        let refuse = |code: &str, text: &str| {
            self.send(
                connection,
                &json!({"type": "remote.event", "remoteSpaceId": remote,
                        "event": {"type": "error", "code": code, "message": text}}),
            );
        };
        let mut frame = m["frame"].clone();
        let kind = frame["type"].as_str().unwrap_or_default().to_owned();
        if !ALLOWLIST.contains(&kind.as_str()) {
            refuse(
                "FORBIDDEN",
                &format!("{kind} cannot be sent to another install"),
            );
            return Ok(());
        }
        if !visiting {
            refuse(
                "FORBIDDEN",
                "This install does not join spaces on other installs (federation.mode)",
            );
            return Ok(());
        }
        let Some(row) = self.own_remote_space(user, remote).await? else {
            refuse("NOT_FOUND", "Space not found");
            return Ok(());
        };
        // The pointer row names the space: a subscription is always to it.
        if kind == "space.subscribe" {
            frame["spaceId"] = row.space_id.clone().into();
        }
        self.track(connection, &row, &frame);
        tracing::debug!(
            kind,
            remote_space_id = row.id,
            connection,
            "Forwarding a frame to the host"
        );
        match self
            .pool
            .request(
                &row.host,
                &row.url,
                "gateway.frame",
                json!({ "frame": frame }),
                &row.handle,
                connection,
            )
            .await
        {
            Ok(_) if kind == "space.subscribe" => {
                if let Some(u) = lock(&self.tracked)
                    .get_mut(connection)
                    .and_then(|t| t.hosts.get_mut(&row.host))
                {
                    u.delivered.insert(row.space_id.clone());
                }
            }
            Ok(_) => {}
            Err(e) => {
                let code = if e.code == "host_unreachable" {
                    "UNAVAILABLE".to_owned()
                } else {
                    e.code.to_uppercase()
                };
                refuse(&code, &e.message);
            }
        }
        Ok(())
    }

    /// `ownRemoteSpace`: the user's live pointer row, `None` for another
    /// user's, a left one or an unknown id.
    async fn own_remote_space(&self, user: &str, id: &str) -> Result<Option<Row>, String> {
        if !crate::pipeline::workspace::is_uuid(id) {
            return Ok(None);
        }
        let state = self.state.upgrade().ok_or("front shut down")?;
        let native = state.native.as_ref().ok_or("no database")?;
        let row: Option<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT id::text, host_instance_id, host_url, space_id::text, member_handle
             FROM remote_spaces WHERE id = $1::uuid AND user_id::text = $2 AND left_at IS NULL",
        )
        .bind(id)
        .bind(user)
        .fetch_optional(&native.db)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(|(id, host, url, space_id, handle)| Row {
            id,
            host,
            url,
            space_id,
            handle,
        }))
    }

    /// `track`: what the frame names, and the pool's retain of the host
    /// while this connection uses it.
    fn track(&self, connection: &str, row: &Row, frame: &Value) {
        let retain = {
            let tracked = lock(&self.tracked);
            !tracked
                .get(connection)
                .is_some_and(|t| t.hosts.contains_key(&row.host))
        };
        // Retained outside the lock: a first retain dials.
        let release = retain.then(|| -> Box<dyn FnOnce() + Send> {
            Box::new(self.pool.retain(&row.host, &row.url))
        });
        self.adopt(connection, row, frame, release);
    }

    /// Records what `track` saw, keeping at most one retain per host.
    fn adopt(
        &self,
        connection: &str,
        row: &Row,
        frame: &Value,
        release: Option<Box<dyn FnOnce() + Send>>,
    ) {
        let mut tracked = lock(&self.tracked);
        let t = tracked
            .entry(connection.to_owned())
            .or_insert_with(|| Tracked {
                hosts: HashMap::new(),
            });
        // Two first frames may both have retained: the one that lost the
        // race gives its retain back, so close releases the host once.
        let mut extra = None;
        let use_ = match t.hosts.entry(row.host.clone()) {
            std::collections::hash_map::Entry::Occupied(o) => {
                extra = release;
                o.into_mut()
            }
            std::collections::hash_map::Entry::Vacant(v) => v.insert(HostUse {
                handle: row.handle.clone(),
                release,
                spaces: vec![],
                last: row.id.clone(),
                rooms: HashMap::new(),
                notes: HashMap::new(),
                space_subs: vec![],
                delivered: HashSet::new(),
                told_down: false,
            }),
        };
        if !use_.spaces.contains(&row.id) {
            use_.spaces.push(row.id.clone());
        }
        use_.last.clone_from(&row.id);
        if let Some(room) = frame["roomId"].as_str() {
            use_.rooms.insert(room.to_owned(), row.id.clone());
        }
        if let Some(note) = frame["noteId"].as_str() {
            use_.notes.insert(note.to_owned(), row.id.clone());
        }
        if frame["type"] == "space.subscribe" {
            use_.space_subs.retain(|(s, _)| *s != row.space_id);
            use_.space_subs.push((row.space_id.clone(), row.id.clone()));
        }
        drop(tracked);
        if let Some(release) = extra {
            release();
        }
    }

    /// `remoteConnectionClosed`: its retains go, and the host drops its
    /// virtual connections (`conn.close`).
    pub(crate) fn connection_closed(self: &Arc<Self>, connection: &str) {
        let Some(t) = lock(&self.tracked).remove(connection) else {
            return;
        };
        for (host, mut use_) in t.hosts {
            if let Some(release) = use_.release.take() {
                release();
            }
            if !self.pool.is_up(&host) {
                continue;
            }
            let me = Arc::clone(self);
            let connection = connection.to_owned();
            tokio::spawn(async move {
                if let Err(e) = me
                    .pool
                    .request(
                        &host,
                        "",
                        "conn.close",
                        json!({}),
                        &use_.handle,
                        &connection,
                    )
                    .await
                {
                    tracing::debug!(err = e.message, host, "conn.close not delivered");
                }
            });
        }
    }

    /// `onHostEvent`: to the connection named, only when it used that
    /// handle there. Room notices and posts' answers are Node's (its REST
    /// and agent connections); a revocation reaches the connections here
    /// that use that space.
    fn on_host_event(&self, host: &str, e: &LinkEvent) {
        if self.answer_post(host, e) || self.addressed_event(host, e) {
            return;
        }
        let body = if e.body.is_object() {
            e.body.clone()
        } else {
            json!({})
        };
        if e.conn == "*" {
            if body["type"] == "space.revoked"
                && let Some(space) = body["spaceId"].as_str()
            {
                self.revoked(host, &e.as_, space, &body);
            }
            return;
        }
        let tracked = lock(&self.tracked);
        let Some(use_) = tracked
            .get(&e.conn)
            .and_then(|t| t.hosts.get(host))
            .filter(|u| u.handle == e.as_)
        else {
            tracing::debug!(
                host,
                conn = e.conn,
                "Host event for no open connection: dropped"
            );
            return;
        };
        let remote = row_for_event(use_, &body);
        if !use_.spaces.iter().any(|id| id == &remote) {
            return;
        }
        drop(tracked);
        self.send(
            &e.conn,
            &json!({ "type": "remote.event", "remoteSpaceId": remote, "event": body }),
        );
    }

    /// `noticeForMember` for `space.revoked`: every connection here using
    /// one of the member's pointer rows to that space.
    fn revoked(&self, host: &str, handle: &str, space: &str, body: &Value) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Some(native) = state.native.as_ref() else {
            return;
        };
        let db = native.db.clone();
        let (host, handle, space, body) = (
            host.to_owned(),
            handle.to_owned(),
            space.to_owned(),
            body.clone(),
        );
        let me = self.state.clone();
        let tracked: Vec<(String, HashSet<String>)> = lock(&self.tracked)
            .iter()
            .filter_map(|(c, t)| {
                t.hosts
                    .get(&host)
                    .map(|u| (c.clone(), u.spaces.iter().cloned().collect()))
            })
            .collect();
        tokio::spawn(async move {
            let rows: Vec<(String,)> = match sqlx::query_as(
                "SELECT id::text FROM remote_spaces
                 WHERE host_instance_id = $1 AND member_handle = $2 AND space_id::text = $3",
            )
            .bind(&host)
            .bind(&handle)
            .bind(&space)
            .fetch_all(&db)
            .await
            {
                Ok(r) => r,
                Err(err) => {
                    tracing::error!(%err, host, "Host notice not handled");
                    return;
                }
            };
            let Some(gw) = me.upgrade().and_then(|s| s.gateway().cloned()) else {
                return;
            };
            for (row,) in rows {
                for (conn, spaces) in &tracked {
                    if spaces.contains(&row) {
                        gw.send_to_connection(
                            conn,
                            &json!({ "type": "remote.event", "remoteSpaceId": row, "event": body }),
                        );
                    }
                }
            }
        });
    }

    /// `onLinkState`: down, every connection using the host is told; up,
    /// their `space.subscribe`s are re-issued first.
    ///
    /// Only what a reconnect lost: a subscription still on its way when the
    /// link first comes up goes with its own request, and a connection that
    /// never heard `down` hears no `up` (Node, whose link is usually already
    /// open from the join, sends neither then).
    fn on_link_state(self: &Arc<Self>, host: &str, up: bool) {
        if !up {
            self.announce(host, "down");
            return;
        }
        let resubscribe: Vec<(String, String, String)> = lock(&self.tracked)
            .iter()
            .filter_map(|(c, t)| t.hosts.get(host).map(|u| (c, u)))
            .flat_map(|(c, u)| {
                u.space_subs
                    .iter()
                    .filter(|(space, row)| u.spaces.contains(row) && u.delivered.contains(space))
                    .map(|(space, _)| (c.clone(), u.handle.clone(), space.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let me = Arc::clone(self);
        let host = host.to_owned();
        tokio::spawn(async move {
            if let Some(state) = me.state.upgrade()
                && let Err(err) = remote_spaces::membership::deliver(&state, &host).await
            {
                tracing::warn!(%err, %host, "Could not deliver pending federation leaves");
            }
            if let Some(state) = me.state.upgrade()
                && let Err(err) = me.sync_listeners(&state, Some(&host)).await
            {
                tracing::warn!(%err, "Could not restore remote room agent subscriptions");
            }
            for (conn, handle, space) in resubscribe {
                let frame = json!({ "frame": { "type": "space.subscribe", "spaceId": space } });
                if let Err(e) = me
                    .pool
                    .request(&host, "", "gateway.frame", frame, &handle, &conn)
                    .await
                {
                    tracing::warn!(err = e.message, "space.subscribe not re-issued");
                }
            }
            me.announce(&host, "up");
        });
    }

    fn announce(&self, host: &str, state: &str) {
        let down = state == "down";
        let sends: Vec<(String, String)> = lock(&self.tracked)
            .iter_mut()
            .filter_map(|(c, t)| t.hosts.get_mut(host).map(|u| (c, u)))
            .filter(|(_, u)| down || u.told_down)
            .flat_map(|(c, u)| {
                u.told_down = down;
                u.spaces
                    .iter()
                    .map(|s| (c.clone(), s.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        for (conn, remote) in sends {
            self.send(
                &conn,
                &json!({ "type": "remote.link", "remoteSpaceId": remote, "state": state }),
            );
        }
    }
}

/// `rowForEvent`: by the room, note or space the event names, else the last
/// pointer row used.
fn row_for_event(use_: &HostUse, body: &Value) -> String {
    let inner = if body["type"] == "event" && body["event"].is_object() {
        body["event"]["payload"].clone()
    } else {
        body.clone()
    };
    let pick = |map: &HashMap<String, String>, key: &str| {
        inner[key].as_str().and_then(|id| map.get(id).cloned())
    };
    pick(&use_.rooms, "roomId")
        .or_else(|| pick(&use_.notes, "noteId"))
        .or_else(|| {
            inner["spaceId"].as_str().and_then(|s| {
                use_.space_subs
                    .iter()
                    .find(|(sp, _)| sp == s)
                    .map(|(_, r)| r.clone())
            })
        })
        .unwrap_or_else(|| use_.last.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_go_to_the_row_they_name() {
        let use_ = HostUse {
            handle: "~a@x".into(),
            release: None,
            spaces: vec!["r1".into(), "r2".into()],
            last: "r2".into(),
            rooms: HashMap::from([("room".into(), "r1".into())]),
            notes: HashMap::new(),
            space_subs: vec![("s1".into(), "r1".into())],
            delivered: HashSet::new(),
            told_down: false,
        };
        let wrapped = json!({"type": "event", "event": {"type": "space.presence", "payload": {"spaceId": "s1"}}});
        assert_eq!(row_for_event(&use_, &wrapped), "r1");
        assert_eq!(
            row_for_event(&use_, &json!({"type": "room.posted", "roomId": "room"})),
            "r1"
        );
        assert_eq!(row_for_event(&use_, &json!({"type": "pong"})), "r2");
    }

    /// Two first frames on one connection both retained the host before
    /// either recorded it: closing the connection must leave no retainer.
    #[tokio::test]
    async fn concurrent_first_frames_release_every_retain() {
        let v = Visitor::new(Weak::new());
        let row = Row {
            id: "r1".into(),
            host: "h".into(),
            url: "wss://h.example".into(),
            space_id: "s1".into(),
            handle: "~a@h".into(),
        };
        let frame = json!({"type": "space.subscribe"});
        let retain = || -> Option<Box<dyn FnOnce() + Send>> {
            Some(Box::new(v.pool.retain(&row.host, &row.url)))
        };
        let (first, second) = (retain(), retain());
        assert_eq!(v.pool.retainers("h"), 2);
        v.adopt("c1", &row, &frame, first);
        v.adopt("c1", &row, &frame, second);
        assert_eq!(v.pool.retainers("h"), 1, "the losing retain is given back");
        v.connection_closed("c1");
        assert_eq!(v.pool.retainers("h"), 0);
    }
}
