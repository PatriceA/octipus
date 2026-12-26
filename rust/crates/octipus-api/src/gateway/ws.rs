//! The upgrade handlers: `/gateway` (`gateway-ws.ts`) and
//! `/ws/browser-bridge` (`websocket.ts`). A request that is not a WebSocket
//! upgrade, or arrives before the gateway exists, goes to Node unchanged.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::{Gateway, Outbound, USER_CHANGED_CLOSE_CODE};
use crate::{AppState, RouteKind};

/// The query parameter `name` of `uri`'s query, URL-decoded.
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    serde_urlencoded::from_str::<Vec<(String, String)>>(query.unwrap_or_default())
        .ok()?
        .into_iter()
        .find_map(|(k, v)| (k == name).then_some(v))
}

fn missing_socket() -> Response {
    crate::pipeline::json_response(
        axum::http::StatusCode::NOT_FOUND,
        &json!({"error":"Not found"}),
    )
}

async fn socket_host(state: &AppState, req: Request) -> (Option<bool>, Request) {
    let Some(native) = state.native.as_ref() else {
        let config = crate::pipeline::settings::Settings::resolve(&[], state.env());
        let artifact = crate::pipeline::on_artifact_host(state.env(), &config, &req);
        return (Some(artifact), req);
    };
    let settings = tokio::time::timeout(
        crate::routes::health::PROBE_TIMEOUT,
        native.settings().current(),
    )
    .await
    .ok()
    .flatten();
    let artifact = settings
        .as_ref()
        .map(|settings| crate::pipeline::on_artifact_host(native.settings().env(), settings, &req));
    (artifact, req)
}

/// Writes what the gateway sends; returns after a close went out or the
/// socket failed.
async fn write(
    mut sink: futures_util::stream::SplitSink<WebSocket, Message>,
    mut rx: UnboundedReceiver<Outbound>,
) {
    while let Some(out) = rx.recv().await {
        let (msg, last) = match out {
            Outbound::Text(t) => (Message::Text(t.into()), false),
            Outbound::Close(code, reason) => (
                Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })),
                true,
            ),
        };
        // A send fails once the client's close was read (tungstenite:
        // `SendAfterClosing`), e.g. an event published while it closed.
        if sink.send(msg).await.is_err() || last {
            break;
        }
    }
    // Flush the close reply tungstenite queued for the client's close;
    // without it the client sees 1006 instead of its own code.
    let _ = sink.close().await;
}

/// `GET /gateway`.
pub(crate) async fn gateway_socket(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let Some(gw) = state.gateway.get().cloned() else {
        return missing_socket();
    };
    let (artifact_viewer_only, req) = socket_host(&state, req).await;
    let (mut parts, _) = req.into_parts();
    let Ok(up) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
        return missing_socket();
    };
    let Some(artifact_viewer_only) = artifact_viewer_only else {
        return crate::pipeline::json_response(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            &json!({"error":"Request context unavailable"}),
        );
    };
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(a)| a.ip());
    let ip = gw.backend.client_ip(&parts.headers, peer).await;
    let workspace = query_param(parts.uri.query(), "workspace");
    let up = match gw.max_frame_bytes() {
        Some(max) => up.max_message_size(max).max_frame_size(max),
        None => up,
    };
    let mut res =
        up.on_upgrade(move |socket| run_gateway(gw, socket, ip, workspace, artifact_viewer_only));
    res.extensions_mut().insert(RouteKind::Native);
    res
}

async fn run_gateway(
    gw: Arc<Gateway>,
    socket: WebSocket,
    ip: String,
    workspace: Option<String>,
    artifact_viewer_only: bool,
) {
    let (mut sink, mut stream) = socket.split();
    let (tx, rx) = unbounded_channel();
    let Some(id) = gw.open(tx.clone(), &ip, workspace, artifact_viewer_only) else {
        let _ = sink
            .send(Message::Close(Some(CloseFrame {
                code: 4003,
                reason: "Connection rejected".into(),
            })))
            .await;
        return;
    };
    tracing::debug!(connection_id = id, ip, "Gateway WS connection opened");
    let mut writer = tokio::spawn(write(sink, rx));
    let mut writer_done = false;
    let (mut code, mut reason) = (None, None);
    loop {
        tokio::select! {
            // The server closed (auth error, timeout, account change): done.
            _ = &mut writer => {
                writer_done = true;
                break;
            }
            frame = stream.next() => match frame {
                Some(Ok(Message::Text(t))) => gw.handle_message(&id, t.as_str()).await,
                Some(Ok(Message::Binary(b))) => gw.handle_message(&id, &String::from_utf8_lossy(&b)).await,
                Some(Ok(Message::Close(f))) => {
                    if let Some(f) = f {
                        code = Some(f.code);
                        reason = Some(f.reason.to_string());
                    } else {
                        code = Some(1005);
                    }
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => {
                    // Over `maxFrameBytes` (or a protocol error): 1009 with an empty
                    // reason, as Node's `ws` (`receiverOnError` closes with the code only).
                    tracing::debug!(%err, connection_id = id, "Gateway WS read failed");
                    let _ = tx.send(Outbound::Close(1009, String::new()));
                    code = Some(1009);
                    break;
                }
                None => break,
            },
        }
    }
    gw.handle_close(&id, code, reason.as_deref());
    drop(tx);
    // Let a pending close frame out; the writer ends once the gateway's
    // sender is gone with the connection.
    if !writer_done {
        finish_writer(writer).await;
    }
    tracing::debug!(connection_id = id, ?code, "Gateway WS connection closed");
}

static BRIDGE_SOCKETS: AtomicU64 = AtomicU64::new(1);

/// `GET /ws/browser-bridge`.
///
/// Always this front's socket once the gateway exists: the extension's
/// connection and `GET /api/health/browser-bridge` read the same
/// [`super::BrowserBridge`], so neither the artifact-host setting nor a
/// missing settings snapshot hands it to Node.
pub(crate) async fn bridge_socket(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let Some(gw) = state.gateway.get().cloned() else {
        return missing_socket();
    };
    if let Some(native) = state.native.as_ref() {
        let settings = tokio::time::timeout(
            crate::routes::health::PROBE_TIMEOUT,
            native.settings().current(),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            Arc::new(crate::pipeline::settings::Settings::resolve(
                &[],
                native.settings().env(),
            ))
        });
        // serve.ts destroys the socket; the closest an HTTP handler gets is
        // the artifact host's 404.
        if crate::pipeline::on_artifact_host(native.settings().env(), &settings, &req) {
            return crate::pipeline::json_response(
                axum::http::StatusCode::NOT_FOUND,
                &json!({"error": "Not found"}),
            );
        }
    }
    let (mut parts, _) = req.into_parts();
    let Ok(up) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
        return missing_socket();
    };
    let token = query_param(parts.uri.query(), "token");
    let bridge = Arc::clone(&state.bridge);
    let tools = Arc::clone(&state.tool_bridge);
    let mut res = up.on_upgrade(move |socket| run_bridge(gw, bridge, tools, socket, token));
    res.extensions_mut().insert(RouteKind::Native);
    res
}

/// The tools' view of a socket: their commands go out as text frames.
fn text_frames(socket: UnboundedSender<Outbound>) -> UnboundedSender<String> {
    let (frames, mut out) = unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(f) = out.recv().await {
            if socket.send(Outbound::Text(f)).is_err() {
                break;
            }
        }
    });
    frames
}

fn close(tx: &UnboundedSender<Outbound>, code: u16, reason: &str) {
    let _ = tx.send(Outbound::Close(code, reason.to_owned()));
}

fn forward_bridge_result(
    bridge: &super::BrowserBridge,
    tools: &octipus_tools::browser_ext::BrowserBridge,
    socket_id: u64,
    frame: &Value,
) {
    bridge.result(
        socket_id,
        &frame["id"],
        frame.get("result"),
        frame.get("error"),
        || {
            tools.handle_result(
                frame["id"].as_str().unwrap_or_default(),
                frame.get("result").cloned().unwrap_or(Value::Null),
                frame["error"].as_str(),
            );
        },
    );
}

/// Send `frame` to the user's web app tabs; how many there were.
fn deliver_to_web(gw: &Gateway, user: &str, frame: &Value) -> usize {
    let tabs = AtomicUsize::new(0);
    gw.broadcast_to_user(user, frame, |ctx| {
        let web = ctx.client_type == "webchat";
        if web {
            tabs.fetch_add(1, Ordering::Relaxed);
        }
        web
    });
    tabs.into_inner()
}

async fn run_bridge(
    gw: Arc<Gateway>,
    bridge: Arc<super::BrowserBridge>,
    tools: Arc<octipus_tools::browser_ext::BrowserBridge>,
    socket: WebSocket,
    token: Option<String>,
) {
    let (sink, mut stream) = socket.split();
    let (tx, rx) = unbounded_channel();
    let mut writer = tokio::spawn(write(sink, rx));
    let mut writer_done = false;
    let socket_id = BRIDGE_SOCKETS.fetch_add(1, Ordering::Relaxed);
    let authed = async {
        let Some(token) = token.filter(|t| !t.is_empty()) else {
            close(&tx, 4001, "Missing authentication token");
            return None;
        };
        let mark = gw.changes.mark();
        // An API token (revocable, per user), else the legacy master key.
        let user = match gw.backend.validate_api_token(&token).await {
            Ok(Some(u)) => Some(u.id),
            Ok(None) => None,
            Err(err) => {
                tracing::error!(%err, "Browser bridge: token check failed");
                None
            }
        };
        if user.is_none()
            && !gw
                .backend
                .master_key()
                .is_some_and(|k| octipus_security::crypto::secure_compare(&token, &k))
        {
            close(&tx, 4001, "Invalid authentication token");
            return None;
        }
        if let Some(user) = &user
            && !bridge.track_unless_changed(socket_id, user, tx.clone(), &gw.changes, mark)
        {
            close(&tx, USER_CHANGED_CLOSE_CODE, "Account changed");
            return None;
        }
        tracing::info!(
            ?user,
            "Browser bridge: WebSocket connected, awaiting handshake"
        );
        let _ = tx.send(Outbound::Text(json!({ "type": "ready" }).to_string()));
        Some(user)
    }
    .await;
    if let Some(user) = authed {
        let mut registered = false;
        loop {
            let frame = tokio::select! {
                _ = &mut writer => {
                    writer_done = true;
                    break;
                }
                frame = stream.next() => frame,
            };
            let text = match frame {
                Some(Ok(Message::Text(t))) => t.as_str().to_owned(),
                Some(Ok(Message::Binary(b))) => String::from_utf8_lossy(&b).into_owned(),
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => continue,
            };
            let parsed: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(error = %err, "Browser bridge: failed to parse message");
                    continue;
                }
            };
            match parsed["type"].as_str() {
                Some("connect") if !registered => {
                    let info = super::bridge::connect_info(&parsed, user.as_deref());
                    bridge.register(socket_id, tx.clone(), info.clone(), || {
                        tools.register_connection(text_frames(tx.clone()), info);
                    });
                    registered = true;
                    let _ = tx.send(Outbound::Text(json!({ "type": "connected" }).to_string()));
                }
                Some("result") => forward_bridge_result(&bridge, &tools, socket_id, &parsed),
                Some("tab_update") => bridge.tab_update(socket_id, parsed.get("tab")),
                // The legacy master key is nobody's, so it reaches no tab.
                Some("element_picked") if registered => {
                    let tabs = user
                        .as_deref()
                        .zip(super::bridge::picked_element(&parsed))
                        .map_or(0, |(user, frame)| deliver_to_web(&gw, user, &frame));
                    let sent = json!({ "type": "element_sent", "tabs": tabs });
                    let _ = tx.send(Outbound::Text(sent.to_string()));
                }
                Some("ping") => {
                    let _ = tx.send(Outbound::Text(json!({ "type": "pong" }).to_string()));
                }
                _ => {}
            }
        }
        bridge.untrack(socket_id);
        bridge.disconnect(socket_id, || tools.handle_disconnect());
    }
    drop(tx);
    if !writer_done {
        finish_writer(writer).await;
    }
}

/// How long a closing socket's writer may take to flush its close frame.
const WRITER_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Let a pending close frame out, then abort the writer: dropping the handle
/// on timeout would detach it, and a peer that stops reading would keep the
/// task and its socket alive.
async fn finish_writer(mut writer: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(WRITER_GRACE, &mut writer)
        .await
        .is_err()
    {
        writer.abort();
        let _ = writer.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{BrowserBridge, UserChanges};

    #[tokio::test(start_paused = true)]
    async fn a_stalled_writer_is_aborted_after_the_grace() {
        let (guard, released) = tokio::sync::oneshot::channel::<()>();
        let writer = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        finish_writer(writer).await;
        // The task, and what it held (the socket), is gone.
        assert!(released.await.is_err());
    }

    /// Conformance `40-gateway-native` ws[8]: the client closed with 1000
    /// while a frame for it was still queued (a `*` event). The failed send
    /// must not skip the close reply, or the client sees 1006.
    #[tokio::test]
    async fn a_frame_queued_after_the_client_closed_keeps_the_close_reply() {
        use tokio_tungstenite::tungstenite::Message as Tm;
        for (code, late) in [
            (1000_u16, Outbound::Text("{\"type\":\"event\"}".into())),
            (1000, Outbound::Close(1001, "Server shutdown".into())),
            (4999, Outbound::Text("late".into())),
        ] {
            let late = std::sync::Mutex::new(Some(late));
            let late = Arc::new(late);
            let app = axum::Router::new().route(
                "/",
                axum::routing::get(move |up: WebSocketUpgrade| {
                    let late = Arc::clone(&late);
                    async move {
                        up.on_upgrade(move |socket| async move {
                            let (sink, mut stream) = socket.split();
                            // The client's close is read first: tungstenite is ClosedByPeer.
                            assert!(matches!(stream.next().await, Some(Ok(Message::Close(_)))));
                            let (tx, rx) = unbounded_channel();
                            let out = late.lock().ok().and_then(|mut l| l.take());
                            tx.send(out.expect("one connection"))
                                .expect("receiver alive");
                            drop(tx);
                            write(sink, rx).await;
                        })
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
                .await
                .expect("connect");
            ws.send(Tm::Close(Some(
                tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code: code.into(),
                    reason: "test done".into(),
                },
            )))
            .await
            .expect("send close");
            let reply = ws.next().await;
            server.abort();
            match reply {
                Some(Ok(Tm::Close(Some(f)))) => {
                    assert_eq!(u16::from(f.code), code);
                    assert_eq!(f.reason.as_str(), "test done");
                }
                other => panic!("no close reply (client sees 1006): {other:?}"),
            }
        }
    }

    #[test]
    fn a_bridge_socket_is_never_left_untracked_across_an_account_change() {
        let (bridge, changes) = (BrowserBridge::default(), UserChanges::default());
        // Changed between the token check (mark) and tracking: refused, untracked.
        let mark = changes.mark();
        changes.mark_user_changed("u");
        let (tx, _rx) = unbounded_channel();
        assert!(!bridge.track_unless_changed(1, "u", tx, &changes, mark));
        assert_eq!(bridge.close_user_sockets("u", 4004, "x"), 0);
        // Changed after admission: the sweep finds the socket.
        let mark = changes.mark();
        let (tx, mut rx) = unbounded_channel();
        assert!(bridge.track_unless_changed(2, "u", tx, &changes, mark));
        changes.mark_user_changed("u");
        assert_eq!(
            bridge.close_user_sockets("u", USER_CHANGED_CLOSE_CODE, "Account changed"),
            1
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(Outbound::Close(
                USER_CHANGED_CLOSE_CODE,
                "Account changed".into()
            ))
        );
    }
}
