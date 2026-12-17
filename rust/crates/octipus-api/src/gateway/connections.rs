//! `ConnectionManager` (src/core/gateway/connection-manager.ts): the
//! pre-auth budget, auth and its timeout, the per-user cap, the rate check
//! and the send helpers.

use std::collections::HashSet;
use std::sync::Arc;

use octipus_agent::hub::{GatewayEvent, NewEvent};
use octipus_security::tokens::looks_like_api_token;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedSender;

use super::protocol::{chat_send_echo, parse_client_message};
use super::{
    Conn, ConnState, ConnectionContext, Gateway, MAX_VIEWERS_PER_ARTIFACT, Outbound,
    USER_CHANGED_CLOSE_CODE, iso, lock, server_timezone,
};

/// A signed-in identity, before the budget and workspace checks.
struct Authed {
    user_id: String,
    is_admin: bool,
    scopes: Vec<String>,
    artifact: Option<(String, i64)>,
}

/// `error` frame.
pub(crate) fn error_frame(code: &str, message: &str, extra: Map<String, Value>) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), "error".into());
    m.insert("code".into(), code.into());
    m.insert("message".into(), message.into());
    m.extend(extra);
    Value::Object(m)
}

impl Gateway {
    /// `handleOpen`: register a socket before auth, or `None` when its
    /// address already holds `max_pre_auth` unauthenticated connections.
    pub fn open(
        &self,
        tx: UnboundedSender<Outbound>,
        ip: &str,
        workspace: Option<String>,
        artifact_viewer_only: bool,
    ) -> Option<String> {
        let id = {
            let mut reg = lock(&self.registry);
            let count = reg.pre_auth_by_ip.get(ip).copied().unwrap_or(0);
            // `randomBytes(16)`; a failed random source refuses the socket.
            let fresh = octipus_security::crypto::generate_token::<16>()
                .inspect_err(|err| tracing::error!(%err, "No connection id"))
                .ok();
            if count >= self.config.max_pre_auth {
                None
            } else if let Some(id) = fresh {
                let seq = reg.next_seq;
                reg.next_seq += 1;
                reg.conns.insert(
                    id.clone(),
                    Conn {
                        seq,
                        tx,
                        open: true,
                        ip: ip.to_owned(),
                        state: ConnState::Authenticating,
                        context: None,
                        auth_timer: self.spawn_auth_timer(&id),
                        expiry_timer: None,
                        workspace_hint: workspace.filter(|w| !w.is_empty()),
                        artifact_viewer_only,
                    },
                );
                reg.pre_auth_by_ip.insert(ip.to_owned(), count + 1);
                Some(id)
            } else {
                return None;
            }
        };
        if id.is_none() {
            tracing::warn!(ip, "Pre-auth connection budget exceeded");
            self.audit(
                "gateway.connection.rejected",
                json!({ "ip": ip, "reason": "pre_auth_budget" }),
            );
        }
        id
    }

    /// Open a virtual socket for an already verified federation member.
    pub(crate) fn open_federated(
        &self,
        tx: UnboundedSender<Outbound>,
        user_id: &str,
        instance: &str,
        rate_key: &str,
    ) -> Option<String> {
        let id = octipus_security::crypto::generate_token::<16>()
            .inspect_err(|err| tracing::error!(%err, "No virtual connection id"))
            .ok()?;
        let now = self.now();
        let context = ConnectionContext {
            connection_id: id.clone(),
            user_id: user_id.to_owned(),
            client_type: "federation".into(),
            ip: String::new(),
            connected_at: now,
            last_activity_at: now,
            session_id: None,
            event_subscriptions: vec!["room.mention".into(), "chat.error".into()],
            resources: HashSet::new(),
            artifact_id: None,
            workspace_id: None,
            scopes: Vec::new(),
            voice_session_id: None,
            hydration_queue: None,
            is_admin: false,
            client_version: None,
            metadata: Map::from_iter([
                ("peerRateKey".to_owned(), json!(rate_key)),
                ("federationInstanceId".to_owned(), json!(instance)),
            ]),
        };
        let mut reg = lock(&self.registry);
        let seq = reg.next_seq;
        reg.next_seq += 1;
        reg.conns.insert(
            id.clone(),
            Conn {
                seq,
                tx,
                open: true,
                ip: String::new(),
                state: ConnState::Active,
                context: Some(context),
                auth_timer: None,
                expiry_timer: None,
                workspace_hint: None,
                artifact_viewer_only: false,
            },
        );
        reg.by_user
            .entry(user_id.to_owned())
            .or_default()
            .push(id.clone());
        Some(id)
    }

    pub(crate) fn clear_federated_rate_key(&self, key: &str) {
        lock(&self.limiter).remove(key);
    }

    fn spawn_auth_timer(&self, id: &str) -> Option<tokio::task::AbortHandle> {
        let rt = tokio::runtime::Handle::try_current().ok()?;
        let me = self.me.clone();
        let id = id.to_owned();
        let wait = self.config.auth_timeout;
        Some(
            rt.spawn(async move {
                tokio::time::sleep(wait).await;
                if let Some(gw) = me.upgrade() {
                    gw.auth_timeout(&id);
                }
            })
            .abort_handle(),
        )
    }

    fn auth_timeout(&self, id: &str) {
        {
            let mut reg = lock(&self.registry);
            let Some(conn) = reg.conns.get_mut(id) else {
                return;
            };
            if conn.state != ConnState::Authenticating {
                return;
            }
            conn.auth_timer = None;
            conn.send(
                &json!({ "type": "auth_error", "reason": "Authentication timeout (5s)" })
                    .to_string(),
            );
            conn.close(4001, "Auth timeout");
        }
        self.handle_close(id, Some(4001), Some("Auth timeout"));
    }

    /// `handleMessage`: one text frame of a connection.
    pub async fn handle_message(self: &Arc<Self>, id: &str, raw: &str) {
        let (state, rate_key, context) = {
            let reg = lock(&self.registry);
            let Some(conn) = reg.conns.get(id) else {
                return;
            };
            let rate_key = conn
                .context
                .as_ref()
                .and_then(|ctx| ctx.metadata.get("peerRateKey").and_then(Value::as_str))
                .unwrap_or(id)
                .to_owned();
            (conn.state, rate_key, conn.context.clone())
        };
        if state == ConnState::Authenticating {
            match parse_client_message(raw) {
                Err(e) => {
                    self.send_to_connection(id, &error_frame("INVALID_MESSAGE", &e, Map::new()));
                }
                Ok(m) if m["type"] != "auth" => self.send_to_connection(
                    id,
                    &error_frame("AUTH_REQUIRED", "First message must be auth", Map::new()),
                ),
                Ok(m) => self.handle_auth(id, &m).await,
            }
            return;
        }
        let (ConnState::Active, Some(context)) = (state, context) else {
            return;
        };
        let message = match parse_client_message(raw) {
            Ok(m) => m,
            Err(e) => {
                let echo = chat_send_echo(serde_json::from_str::<Value>(raw).ok().as_ref());
                self.send_to_connection(id, &error_frame("INVALID_MESSAGE", &e, echo));
                return;
            }
        };
        let kind = message["type"].as_str().unwrap_or_default().to_owned();
        let now = self.now();
        if let Err(retry) = lock(&self.limiter).check(&rate_key, &kind, now) {
            let secs = (retry + 999) / 1000;
            self.send_to_connection(
                id,
                &error_frame(
                    "RATE_LIMITED",
                    &format!("Rate limited. Retry after {secs}s"),
                    chat_send_echo(Some(&message)),
                ),
            );
            self.audit(
                "gateway.rate_limit.hit",
                json!({ "userId": context.user_id, "action": kind, "connectionId": id }),
            );
            return;
        }
        let context = self
            .with_context(id, |ctx| {
                ctx.last_activity_at = now;
                ctx.clone()
            })
            .unwrap_or(context);
        self.route_message(id, &context, message);
    }

    async fn authenticate(
        &self,
        msg: &Value,
        viewer_only: bool,
    ) -> Result<Result<Authed, String>, String> {
        let method = msg["method"].as_str().unwrap_or_default();
        let creds = &msg["credentials"];
        let fail = |r: &str| Ok(Err(r.to_owned()));
        if viewer_only && method != "artifact_token" {
            return fail("Only artifact viewers sign in on the artifact host");
        }
        match method {
            "session_token" => {
                // `msg.credentials.token as string`: any non-empty value is sent on.
                let Some(token) = creds.get("token").filter(|t| js_truthy(t)) else {
                    return fail("Missing token");
                };
                match self.backend.validate_session(&js_string(token)).await? {
                    Some(u) => Ok(Ok(Authed {
                        user_id: u.id,
                        is_admin: u.is_admin,
                        scopes: vec![],
                        artifact: None,
                    })),
                    None => fail("Invalid or expired session"),
                }
            }
            "api_key" => {
                let Some(key) = creds.get("key").filter(|k| js_truthy(k)) else {
                    return fail("Missing API key");
                };
                let Value::String(key) = key else {
                    return fail("Invalid API key");
                };
                if !looks_like_api_token(key) {
                    return fail("Invalid API key");
                }
                match self.backend.validate_api_token(key).await? {
                    Some(u) => Ok(Ok(Authed {
                        user_id: u.id,
                        is_admin: u.is_admin,
                        scopes: u.scopes,
                        artifact: None,
                    })),
                    None => fail("Invalid API key"),
                }
            }
            "artifact_token" => {
                if !self.backend.artifacts_module_on().await? {
                    return fail("Artifact not found");
                }
                let (Some(Value::String(aid)), Some(Value::String(token))) =
                    (creds.get("artifactId"), creds.get("token"))
                else {
                    return fail("Missing artifact id or token");
                };
                if aid.is_empty() || token.is_empty() {
                    return fail("Missing artifact id or token");
                }
                match self.backend.authorize_artifact_viewer(token, aid).await? {
                    Some(exp) => Ok(Ok(Authed {
                        user_id: format!("artifact:{aid}"),
                        is_admin: false,
                        scopes: vec![],
                        artifact: Some((aid.clone(), exp)),
                    })),
                    None => fail("Invalid or expired artifact token"),
                }
            }
            other => fail(&format!("Unknown auth method: {other}")),
        }
    }

    #[allow(clippy::too_many_lines)] // Node's handleAuth, step by step
    async fn handle_auth(self: &Arc<Self>, id: &str, msg: &Value) {
        let Some((ip, viewer_only, hint)) = lock(&self.registry).conns.get(id).map(|c| {
            (
                c.ip.clone(),
                c.artifact_viewer_only,
                c.workspace_hint.clone(),
            )
        }) else {
            return;
        };
        // Taken before the credential is checked: see the re-check below.
        let mark = self.changes.mark();
        let outcome = async {
            let authed = match self.authenticate(msg, viewer_only).await? {
                Ok(a) => a,
                Err(reason) => return Ok(Ok(Err(reason))),
            };
            let viewer = authed.artifact.is_some();
            let cap = if viewer {
                MAX_VIEWERS_PER_ARTIFACT
            } else {
                self.backend.max_connections_per_user().await
            };
            let held = lock(&self.registry)
                .by_user
                .get(&authed.user_id)
                .map_or(0, Vec::len);
            if held > 0 && held >= cap {
                return Ok(Err(Some(authed.user_id)));
            }
            let workspace = if viewer {
                None
            } else {
                match self
                    .backend
                    .resolve_workspace(&authed.user_id, hint.as_deref())
                    .await?
                {
                    Some(w) => Some(w),
                    None => return Ok(Err(None)),
                }
            };
            Ok::<_, String>(Ok(Ok((authed, workspace))))
        }
        .await;
        // Ok(Err(Some(user))): over the budget (audited after the refusal,
        // as Node does); Ok(Err(None)): unknown workspace.
        let (authed, workspace) = match outcome {
            Ok(Ok(Ok(v))) => v,
            Ok(Ok(Err(reason))) => return self.send_auth_error(id, &ip, &reason),
            Ok(Err(None)) => return self.send_auth_error(id, &ip, "Unknown workspace"),
            Ok(Err(Some(user_id))) => {
                self.send_auth_error(id, &ip, "Too many connections");
                let viewer = user_id.starts_with("artifact:");
                self.audit(
                    "gateway.connection.rejected",
                    json!({ "userId": user_id,
                        "reason": if viewer { "artifact_viewer_budget" } else { "user_budget" } }),
                );
                return;
            }
            Err(err) => {
                tracing::error!(%err, connection_id = id, "Auth error");
                return self.send_auth_error(id, &ip, "Internal auth error");
            }
        };
        let now = self.now();
        let client_type = msg["clientType"].as_str().unwrap_or_default().to_owned();
        let client_version = msg["clientVersion"].as_str().map(str::to_owned);
        {
            let mut reg = lock(&self.registry);
            // Closed while the credential was checked: nothing to upgrade.
            let Some(conn) = reg.conns.get_mut(id) else {
                return;
            };
            if let Some(t) = conn.auth_timer.take() {
                t.abort();
            }
            conn.state = ConnState::Active;
            conn.context = Some(ConnectionContext {
                connection_id: id.to_owned(),
                user_id: authed.user_id.clone(),
                session_id: None,
                client_type: client_type.clone(),
                ip: ip.clone(),
                connected_at: now,
                last_activity_at: now,
                event_subscriptions: vec!["*".to_owned()],
                resources: HashSet::new(),
                artifact_id: authed.artifact.as_ref().map(|(a, _)| a.clone()),
                workspace_id: workspace,
                scopes: authed.scopes.clone(),
                voice_session_id: None,
                hydration_queue: None,
                is_admin: authed.is_admin,
                client_version,
                metadata: Map::new(),
            });
            release_pre_auth(&mut reg.pre_auth_by_ip, &ip);
            reg.by_user
                .entry(authed.user_id.clone())
                .or_default()
                .push(id.to_owned());
        }
        // Deactivated or changed while authenticating: the sweep may have run
        // before this connection was registered.
        if self.changes.changed_since(&authed.user_id, mark) {
            self.close_user_connection(id, USER_CHANGED_CLOSE_CODE, "Account changed");
            return;
        }
        if let Some((_, exp)) = &authed.artifact {
            self.spawn_expiry(id, exp.saturating_mul(1000).saturating_sub(now).max(0));
        }
        let capabilities: Vec<&str> = if authed.artifact.is_some() {
            vec!["subscribe", "ping"]
        } else {
            let mut caps = vec![
                "chat",
                "subscribe",
                "commands",
                "ping",
                "agent.stop",
                "session.stop",
            ];
            if authed.is_admin {
                caps.push("admin");
            }
            caps
        };
        let mut ok = json!({
            "type": "auth_ok",
            "connectionId": id,
            "userId": authed.user_id,
            "capabilities": capabilities,
            "serverTime": iso(now),
            "serverTimezone": server_timezone(),
        });
        if let Some(max) = self.config.max_frame_bytes {
            ok["maxFrameBytes"] = json!(max);
        }
        self.send_to_connection(id, &ok);
        self.audit(
            "gateway.auth.success",
            json!({ "userId": authed.user_id, "connectionId": id, "method": msg["method"],
                "clientType": client_type, "ip": ip, "trustLevel": "user" }),
        );
        tracing::info!(
            connection_id = id,
            user_id = authed.user_id,
            client_type,
            "Gateway connection authenticated"
        );
    }

    fn spawn_expiry(&self, id: &str, after_ms: i64) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.me.clone();
        let cid = id.to_owned();
        let wait = std::time::Duration::from_millis(u64::try_from(after_ms).unwrap_or(0));
        let handle = rt
            .spawn(async move {
                tokio::time::sleep(wait).await;
                if let Some(gw) = me.upgrade() {
                    gw.close_user_connection(&cid, 4001, "Artifact token expired");
                }
            })
            .abort_handle();
        if let Some(conn) = lock(&self.registry).conns.get_mut(id) {
            conn.expiry_timer = Some(handle);
        } else {
            handle.abort();
        }
    }

    /// `sendAuthError`: tell, audit and close; the transport's close
    /// callback (`handle_close`) drops the bookkeeping.
    fn send_auth_error(&self, id: &str, ip: &str, reason: &str) {
        if let Some(conn) = lock(&self.registry).conns.get_mut(id) {
            conn.send(&json!({ "type": "auth_error", "reason": reason }).to_string());
            conn.close(4001, reason);
        }
        self.audit(
            "gateway.auth.failure",
            json!({ "ip": ip, "reason": reason }),
        );
    }

    /// `handleClose`: forget a connection (idempotent).
    pub fn handle_close(&self, id: &str, code: Option<u16>, reason: Option<&str>) {
        let context = {
            let mut reg = lock(&self.registry);
            let Some(mut conn) = reg.conns.remove(id) else {
                return;
            };
            conn.abort_timers();
            if let Some(ctx) = &conn.context
                && let Some(ids) = reg.by_user.get_mut(&ctx.user_id)
            {
                ids.retain(|c| c != id);
                if ids.is_empty() {
                    reg.by_user.remove(&ctx.user_id);
                }
            }
            if conn.state == ConnState::Authenticating {
                release_pre_auth(&mut reg.pre_auth_by_ip, &conn.ip);
            }
            conn.context
        };
        lock(&self.limiter).remove(id);
        let Some(ctx) = context else {
            return;
        };
        let reason = match reason.filter(|r| !r.is_empty()) {
            Some(r) => r.to_owned(),
            None => format!(
                "code:{}",
                code.map_or("undefined".to_owned(), |c| c.to_string())
            ),
        };
        self.audit(
            "gateway.connection.close",
            json!({ "userId": ctx.user_id, "connectionId": id, "clientType": ctx.client_type,
                "duration": self.now() - ctx.connected_at, "reason": reason }),
        );
        let handler = lock(&self.closed_handler).clone();
        if let Some(h) = handler {
            h(&ctx);
        }
    }

    /// `closeUserConnections`: end every connection of a user (deactivated,
    /// admin flag changed). Returns how many were closed.
    pub fn close_user_connections(&self, user_id: &str, code: u16, reason: &str) -> usize {
        let ids = lock(&self.registry)
            .by_user
            .get(user_id)
            .cloned()
            .unwrap_or_default();
        for id in &ids {
            self.close_user_connection(id, code, reason);
        }
        if !ids.is_empty() {
            tracing::info!(
                user_id,
                count = ids.len(),
                reason,
                "Closed user gateway connections"
            );
        }
        ids.len()
    }

    /// `closeArtifactViewers`.
    pub fn close_artifact_viewers(&self, artifact_id: &str, code: u16, reason: &str) -> usize {
        self.close_user_connections(&format!("artifact:{artifact_id}"), code, reason)
    }

    /// Close one connection and drop its bookkeeping now.
    pub fn close_user_connection(&self, id: &str, code: u16, reason: &str) {
        {
            let mut reg = lock(&self.registry);
            let Some(conn) = reg.conns.get_mut(id) else {
                return;
            };
            conn.state = ConnState::Draining;
            conn.close(code, reason);
        }
        self.handle_close(id, Some(code), Some(reason));
    }

    /// The context of a connection, changed in place (handlers set
    /// `voice_session_id`, …).
    pub fn with_context<R>(
        &self,
        id: &str,
        f: impl FnOnce(&mut ConnectionContext) -> R,
    ) -> Option<R> {
        lock(&self.registry)
            .conns
            .get_mut(id)
            .and_then(|c| c.context.as_mut())
            .map(f)
    }

    /// `getConnectionsByUser` (contexts of the authenticated ones).
    #[must_use]
    pub fn connections_by_user(&self, user_id: &str) -> Vec<ConnectionContext> {
        let reg = lock(&self.registry);
        reg.by_user
            .get(user_id)
            .into_iter()
            .flatten()
            .filter_map(|id| reg.conns.get(id)?.context.clone())
            .collect()
    }

    /// `getActiveConnections`.
    #[must_use]
    pub fn active_connections(&self) -> Vec<ConnectionContext> {
        let reg = lock(&self.registry);
        let mut active: Vec<&Conn> = reg
            .conns
            .values()
            .filter(|c| c.state == ConnState::Active)
            .collect();
        active.sort_unstable_by_key(|c| c.seq);
        active.iter().filter_map(|c| c.context.clone()).collect()
    }

    /// `getConnectionCount`: `(total, authenticated, pre-auth)`.
    #[must_use]
    pub fn connection_count(&self) -> (usize, usize, usize) {
        let reg = lock(&self.registry);
        let active = reg
            .conns
            .values()
            .filter(|c| c.state == ConnState::Active)
            .count();
        (reg.conns.len(), active, reg.conns.len() - active)
    }

    pub fn send_to_connection(&self, id: &str, msg: &Value) {
        if let Some(conn) = lock(&self.registry).conns.get(id) {
            conn.send(&msg.to_string());
        }
    }

    pub fn send_to_user(&self, user_id: &str, msg: &Value) {
        self.broadcast_to_user(user_id, msg, |_| true);
    }

    /// `broadcast`: every authenticated connection `filter` accepts.
    pub fn broadcast(&self, msg: &Value, filter: impl Fn(&ConnectionContext) -> bool) {
        let frame = msg.to_string();
        for conn in lock(&self.registry).conns.values() {
            if conn.state == ConnState::Active
                && let Some(ctx) = &conn.context
                && filter(ctx)
            {
                conn.send(&frame);
            }
        }
    }

    /// `broadcastToUser`: [`Self::broadcast`] over one user's connections.
    pub fn broadcast_to_user(
        &self,
        user_id: &str,
        msg: &Value,
        filter: impl Fn(&ConnectionContext) -> bool,
    ) {
        let frame = msg.to_string();
        let reg = lock(&self.registry);
        for id in reg.by_user.get(user_id).into_iter().flatten() {
            if let Some(conn) = reg.conns.get(id)
                && conn.state == ConnState::Active
                && let Some(ctx) = &conn.context
                && filter(ctx)
            {
                conn.send(&frame);
            }
        }
    }

    /// `drain`: shut every connection down.
    pub fn drain(&self) {
        let mut reg = lock(&self.registry);
        tracing::info!(
            connections = reg.conns.len(),
            "Draining gateway connections"
        );
        let shutdown =
            error_frame("SERVER_SHUTDOWN", "Server shutting down", Map::new()).to_string();
        for conn in reg.conns.values_mut() {
            conn.state = ConnState::Draining;
            conn.abort_timers();
            conn.send(&shutdown);
            conn.close(1001, "Server shutdown");
        }
        reg.conns.clear();
        reg.by_user.clear();
        reg.pre_auth_by_ip.clear();
        drop(reg);
        lock(&self.limiter).clear();
    }

    /// `emitAuditEvent`: an internal-bus `audit` event, never sent to a client.
    pub(crate) fn audit(&self, event: &str, data: Value) {
        let mut payload = Map::new();
        payload.insert("originalType".into(), event.into());
        if let Value::Object(d) = data {
            payload.extend(d);
        }
        let user_id = payload
            .get("userId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.hub.bus().publish(&GatewayEvent {
            event: NewEvent::new(
                "audit",
                "gateway",
                user_id.as_deref(),
                None,
                Value::Object(payload),
            ),
            id: format!(
                "audit-{}",
                octipus_security::crypto::generate_token::<8>().unwrap_or_default()
            ),
            timestamp: self.now(),
        });
    }
}

fn release_pre_auth(map: &mut std::collections::HashMap<String, usize>, ip: &str) {
    match map.get(ip).copied() {
        Some(n) if n > 1 => {
            map.insert(ip.to_owned(), n - 1);
        }
        _ => {
            map.remove(ip);
        }
    }
}

/// JavaScript truthiness of a JSON value.
pub(super) fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// What the validator receives for a non-string token: its JS string form is
/// never a valid session key, so any rendering that differs from a real
/// token answers the same `null`.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
