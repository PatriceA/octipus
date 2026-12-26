//! `src/api/browser-bridge.ts` and `user-sockets.ts`: the one browser
//! extension connection, commands to it with their pending results, and the
//! per-user list of such sockets closed on an account change.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use super::{Outbound, lock};

/// `DEFAULT_TIMEOUT` of `sendCommand`.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

type Pending = oneshot::Sender<Result<Value, String>>;

#[derive(Default)]
struct BridgeState {
    /// The connected extension socket: its id and sender.
    socket: Option<(u64, UnboundedSender<Outbound>)>,
    pending: HashMap<String, Pending>,
    info: Map<String, Value>,
    last_tab: Option<Value>,
}

/// `BrowserBridgeService`.
#[derive(Default)]
pub struct BrowserBridge {
    state: Mutex<BridgeState>,
    /// Socket id → (user, sender): `trackUserSocket`.
    by_user: Mutex<HashMap<u64, (String, UnboundedSender<Outbound>)>>,
}

impl std::fmt::Debug for BrowserBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserBridge").finish_non_exhaustive()
    }
}

impl BrowserBridge {
    #[must_use]
    pub fn connected(&self) -> bool {
        lock(&self.state).socket.is_some()
    }

    /// `registerConnection`: a newer extension socket replaces the old one.
    pub(crate) fn register(
        &self,
        socket: u64,
        tx: UnboundedSender<Outbound>,
        info: Map<String, Value>,
        replace_tool_socket: impl FnOnce(),
    ) {
        let mut s = lock(&self.state);
        if let Some((_, old)) = s.socket.take() {
            let _ = old.send(Outbound::Close(4001, "Replaced by new connection".into()));
            reject_all(&mut s.pending, "Browser extension reconnected");
        }
        tracing::info!(version = ?info.get("version"), tab_count = ?info.get("tabCount"), "Browser extension connected");
        s.socket = Some((socket, tx));
        s.info = info;
        // Keep the gateway and tool views of the active socket in sync.
        replace_tool_socket();
    }

    /// Remove only the connection that is closing.
    pub(crate) fn disconnect(&self, socket: u64, disconnect_tools: impl FnOnce()) {
        let mut s = lock(&self.state);
        if s.socket
            .as_ref()
            .is_none_or(|(active, _)| *active != socket)
        {
            return;
        }
        s.socket = None;
        reject_all(&mut s.pending, "Browser extension disconnected");
        disconnect_tools();
        tracing::info!("Browser extension disconnected");
    }

    /// `handleResult`.
    pub(crate) fn result(
        &self,
        socket: u64,
        id: &Value,
        result: Option<&Value>,
        error: Option<&Value>,
        forward_tools: impl FnOnce(),
    ) {
        let Some(id) = id.as_str() else { return };
        let mut s = lock(&self.state);
        if s.socket
            .as_ref()
            .is_none_or(|(active, _)| *active != socket)
        {
            return;
        }
        forward_tools();
        let Some(tx) = s.pending.remove(id) else {
            return;
        };
        let outcome = match error.filter(|e| super::connections::js_truthy(e)) {
            Some(e) => Err(e.as_str().map_or_else(|| e.to_string(), str::to_owned)),
            None => Ok(result.cloned().unwrap_or(Value::Null)),
        };
        let _ = tx.send(outcome);
    }

    /// `handleTabUpdate`.
    pub(crate) fn tab_update(&self, socket: u64, tab: Option<&Value>) {
        let mut s = lock(&self.state);
        if s.socket
            .as_ref()
            .is_some_and(|(active, _)| *active == socket)
        {
            s.last_tab = tab.cloned();
        }
    }

    /// `sendCommand`: run a command in the extension and wait for its result.
    ///
    /// # Errors
    /// Not connected, a send failure, the extension's error or the timeout.
    pub async fn send_command(
        &self,
        command: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = octipus_security::crypto::generate_token::<16>()
            .map_err(|e| format!("Failed to send command: {e}"))?;
        let (tx, rx) = oneshot::channel();
        {
            let mut s = lock(&self.state);
            let Some((_, socket)) = &s.socket else {
                return Err("Browser extension is not connected. Open Chromium with Octipus extension installed.".into());
            };
            let frame =
                json!({ "type": "command", "id": id, "command": command, "params": params });
            if socket.send(Outbound::Text(frame.to_string())).is_err() {
                return Err("Failed to send command: socket closed".into());
            }
            s.pending.insert(id.clone(), tx);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err("Browser extension disconnected".into()),
            Err(_) => {
                lock(&self.state).pending.remove(&id);
                Err(format!(
                    "Browser command \"{command}\" timed out after {}ms",
                    timeout.as_millis()
                ))
            }
        }
    }

    /// `getStatus`.
    #[must_use]
    pub fn status(&self) -> Value {
        let s = lock(&self.state);
        json!({ "connected": s.socket.is_some(), "extensionInfo": s.info, "pendingCommands": s.pending.len() })
    }

    /// `trackUserSocket`, then the account-change re-check. Tracking first
    /// closes the window where a change marked after the check sweeps before
    /// the socket is tracked (as `connections.rs` registers before checking).
    /// Returns false, untracked, when `user_id` changed since `mark`.
    pub(crate) fn track_unless_changed(
        &self,
        socket: u64,
        user_id: &str,
        tx: UnboundedSender<Outbound>,
        changes: &super::UserChanges,
        mark: u64,
    ) -> bool {
        lock(&self.by_user).insert(socket, (user_id.to_owned(), tx));
        if changes.changed_since(user_id, mark) {
            self.untrack(socket);
            return false;
        }
        true
    }

    pub(crate) fn untrack(&self, socket: u64) {
        lock(&self.by_user).remove(&socket);
    }

    /// `closeUserSockets`: returns how many were closed.
    pub fn close_user_sockets(&self, user_id: &str, code: u16, reason: &str) -> usize {
        let mut map = lock(&self.by_user);
        let ids: Vec<u64> = map
            .iter()
            .filter(|(_, (u, _))| u == user_id)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            if let Some((_, tx)) = map.remove(id) {
                let _ = tx.send(Outbound::Close(code, reason.to_owned()));
            }
        }
        ids.len()
    }
}

fn reject_all(pending: &mut HashMap<String, Pending>, reason: &str) {
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(reason.to_owned()));
    }
}

/// The `browser.element` frame for the web app from the extension's
/// `element_picked`: known fields only, each cut to size. `None` without a
/// selector. It is page content, so the app shows it and the person decides.
pub(crate) fn picked_element(parsed: &Value) -> Option<Value> {
    let text = |key: &str, max: usize| -> String {
        parsed["element"][key]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(max)
            .collect()
    };
    let selector = text("selector", 1_000);
    if selector.is_empty() {
        return None;
    }
    let mut out = json!({"type": "browser.element", "selector": selector,
        "url": text("url", 2_000), "title": text("title", 300),
        "html": text("html", 12_000), "styles": text("styles", 6_000)});
    if let Some(image) = parsed["screenshot"]
        .as_str()
        .filter(|s| s.starts_with("data:image/png;base64,") && s.len() <= 2_000_000)
    {
        out["screenshot"] = image.into();
    }
    Some(out)
}

/// The `connect` frame's extension info, validated as websocket.ts does.
pub(crate) fn connect_info(parsed: &Value, user_id: Option<&str>) -> Map<String, Value> {
    let mut info = Map::new();
    info.insert("userId".into(), user_id.map_or(Value::Null, Value::from));
    let browser_id = parsed["browserId"]
        .as_str()
        .filter(|b| b.len() == 36 && b.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'));
    info.insert(
        "browserId".into(),
        browser_id.map_or(Value::Null, Value::from),
    );
    info.insert(
        "loginProtected".into(),
        Value::Bool(parsed["loginProtected"] == true),
    );
    info.insert(
        "loginWorkspaceId".into(),
        match &parsed["loginWorkspaceId"] {
            v @ Value::String(_) => v.clone(),
            _ => Value::Null,
        },
    );
    info.insert(
        "loginUnsafe".into(),
        Value::Bool(parsed["loginUnsafe"] == true),
    );
    let caps: Vec<Value> = parsed["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c.is_string())
        .take(30)
        .cloned()
        .collect();
    info.insert("capabilities".into(), Value::Array(caps));
    for key in ["version", "tabCount", "userAgent"] {
        info.insert(key.into(), parsed.get(key).cloned().unwrap_or(Value::Null));
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn a_picked_element_keeps_only_bounded_known_fields() {
        let out = picked_element(
            &json!({"element": {"selector": "#save", "html": "x".repeat(20_000),
            "url": "https://example.com/", "extra": "no"}, "screenshot": "data:text/html,no"}),
        )
        .unwrap();
        assert_eq!(out["type"], "browser.element");
        assert_eq!(out["html"].as_str().unwrap().len(), 12_000);
        assert_eq!(out["title"], "");
        assert!(out.get("extra").is_none() && out.get("screenshot").is_none());
        let image =
            json!({"element": {"selector": "p"}, "screenshot": "data:image/png;base64,AA=="});
        assert_eq!(
            picked_element(&image).unwrap()["screenshot"],
            "data:image/png;base64,AA=="
        );
        assert!(picked_element(&json!({"element": {"html": "<p>"}})).is_none());
    }

    #[tokio::test]
    async fn command_round_trip_and_replacement() {
        let bridge = Arc::new(BrowserBridge::default());
        assert!(
            bridge
                .send_command("x", json!({}), Duration::from_millis(10))
                .await
                .unwrap_err()
                .starts_with("Browser extension is not connected")
        );
        let (tx, mut rx) = unbounded_channel();
        bridge.register(1, tx, Map::new(), || {});
        let b = Arc::clone(&bridge);
        let call = tokio::spawn(async move {
            b.send_command("tabs", json!({"a": 1}), DEFAULT_COMMAND_TIMEOUT)
                .await
        });
        let Some(Outbound::Text(frame)) = rx.recv().await else {
            panic!("no command frame")
        };
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["command"], "tabs");
        bridge.result(1, &frame["id"], Some(&json!([1])), None, || {});
        assert_eq!(call.await.unwrap(), Ok(json!([1])));
        // A new extension socket closes the old one.
        let (tx2, _rx2) = unbounded_channel();
        bridge.register(2, tx2, Map::new(), || {});
        assert_eq!(
            rx.recv().await,
            Some(Outbound::Close(4001, "Replaced by new connection".into()))
        );
        let err = bridge
            .send_command("x", json!({}), Duration::from_millis(20))
            .await
            .unwrap_err();
        assert_eq!(err, "Browser command \"x\" timed out after 20ms");
    }

    #[tokio::test]
    async fn stale_socket_cleanup_and_results_leave_replacement_browser_working() {
        let bridge = BrowserBridge::default();
        let tools = Arc::new(octipus_tools::browser_ext::BrowserBridge::default());
        let (old_tx, mut old_rx) = unbounded_channel();
        let (old_tools, _old_requests) = unbounded_channel();
        bridge.register(1, old_tx, Map::new(), || {
            tools.register_connection(old_tools, Map::new());
        });
        let (new_tx, _new_rx) = unbounded_channel();
        let (new_tools, mut requests) = unbounded_channel();
        bridge.register(2, new_tx, Map::new(), || {
            tools.register_connection(new_tools, Map::new());
        });
        assert!(matches!(old_rx.try_recv(), Ok(Outbound::Close(4001, _))));

        let tools_for_call = Arc::clone(&tools);
        let pending = tokio::spawn(async move {
            tools_for_call
                .send_command("observe", json!({}), DEFAULT_COMMAND_TIMEOUT)
                .await
        });
        let frame = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .expect("replacement should receive its command")
            .unwrap();
        let request: Value = serde_json::from_str(&frame).unwrap();

        bridge.disconnect(1, || tools.handle_disconnect());
        bridge.disconnect(3, || tools.handle_disconnect());
        assert!(bridge.connected() && tools.status().connected);
        let id = request["id"].as_str().unwrap();
        bridge.result(1, &request["id"], None, None, || {
            tools.handle_result(id, json!("stale"), None);
        });
        bridge.result(2, &request["id"], None, None, || {
            tools.handle_result(id, json!("current"), None);
        });
        assert_eq!(pending.await.unwrap(), Ok(json!("current")));
        bridge.disconnect(2, || tools.handle_disconnect());
        assert!(!bridge.connected() && !tools.status().connected);
    }
}
