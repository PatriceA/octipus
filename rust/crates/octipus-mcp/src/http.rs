//! Legacy HTTP+SSE transport (port of `mcp-server/src/http.ts` and the SDK's
//! `SSEServerTransport`): `GET /sse` opens a session stream whose first event
//! names `/messages?sessionId=…`, `POST` there carries client messages.
//! Every session owns its own server and module refresh.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_channel::mpsc::{UnboundedSender, unbounded};
use futures_util::StreamExt as _;
use rmcp::ServiceExt as _;
use rmcp::service::{RoleServer, RxJsonRpcMessage, TxJsonRpcMessage};
use subtle::ConstantTimeEq as _;
use tokio_util::sync::CancellationToken;

use crate::server::OctipusServer;

/// The SDK's `MAXIMUM_MESSAGE_SIZE` ('4mb').
const MAX_MESSAGE: usize = 4 * 1024 * 1024;

struct Session {
    inbound: UnboundedSender<RxJsonRpcMessage<RoleServer>>,
    cancel: CancellationToken,
}

pub struct Bridge {
    key: Vec<u8>,
    origins: HashSet<String>,
    sessions: Mutex<HashMap<String, Session>>,
    stopping: AtomicBool,
    /// A fresh server per session, sharing the catalog and backend client.
    make_server: Box<dyn Fn() -> OctipusServer + Send + Sync>,
}

impl Bridge {
    pub fn new(
        api_key: &str,
        origins: &[String],
        make_server: Box<dyn Fn() -> OctipusServer + Send + Sync>,
    ) -> Result<Arc<Self>, String> {
        if api_key.trim().is_empty() {
            return Err("MCP_API_KEY is required for HTTP transport".into());
        }
        Ok(Arc::new(Self {
            key: api_key.as_bytes().to_vec(),
            origins: origins
                .iter()
                .map(|o| o.trim().to_owned())
                .filter(|o| !o.is_empty())
                .collect(),
            sessions: Mutex::default(),
            stopping: AtomicBool::new(false),
            make_server,
        }))
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new().fallback(dispatch).with_state(self.clone())
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Refuse new requests and end every session stream.
    pub fn close(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        for (_, session) in self.sessions().drain() {
            session.cancel.cancel();
        }
    }
}

fn respond(status: StatusCode, error: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "error": error }).to_string(),
    )
        .into_response()
}

fn plain(status: StatusCode, text: String) -> Response {
    (status, text).into_response()
}

async fn dispatch(State(bridge): State<Arc<Bridge>>, req: Request) -> Response {
    if bridge.stopping.load(Ordering::SeqCst) {
        return respond(StatusCode::SERVICE_UNAVAILABLE, "Server shutting down");
    }
    let origin = req.headers().get(header::ORIGIN).cloned();
    if let Some(origin) = &origin
        && !origin.to_str().is_ok_and(|o| bridge.origins.contains(o))
    {
        return respond(StatusCode::FORBIDDEN, "Origin not allowed");
    }
    let mut cors = HeaderMap::new();
    cors.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(origin) = origin {
        cors.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    cors.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization"),
    );
    cors.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    (cors, route(&bridge, req).await).into_response()
}

async fn route(bridge: &Arc<Bridge>, req: Request) -> Response {
    let path = req.uri().path().to_owned();
    let expected = if path == "/messages" {
        Method::POST
    } else {
        Method::GET
    };
    if !["/sse", "/messages", "/health"].contains(&path.as_str()) {
        return respond(StatusCode::NOT_FOUND, "Not found");
    }
    if req.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if req.method() != expected {
        let mut res = respond(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
        if let Ok(allow) = HeaderValue::from_str(&format!("{expected}, OPTIONS")) {
            res.headers_mut().insert(header::ALLOW, allow);
        }
        return res;
    }
    if path == "/health" {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"status":"ok","transport":"http"}"#,
        )
            .into_response();
    }
    let supplied = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    if supplied.len() != bridge.key.len() || !bool::from(supplied.as_bytes().ct_eq(&bridge.key)) {
        return respond(StatusCode::UNAUTHORIZED, "Invalid or missing MCP API key");
    }
    if path == "/messages" {
        post_message(bridge, req).await
    } else {
        open_session(bridge)
    }
}

async fn post_message(bridge: &Bridge, req: Request) -> Response {
    let id = req
        .uri()
        .query()
        .and_then(|q| serde_urlencoded::from_str::<Vec<(String, String)>>(q).ok())
        .and_then(|pairs| {
            pairs
                .into_iter()
                .find(|(k, _)| k == "sessionId")
                .map(|(_, v)| v)
        });
    let Some(inbound) = id.and_then(|id| bridge.sessions().get(&id).map(|s| s.inbound.clone()))
    else {
        return respond(StatusCode::BAD_REQUEST, "Missing or unknown sessionId");
    };
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media.is_empty() {
        return plain(
            StatusCode::BAD_REQUEST,
            "TypeError: invalid media type".into(),
        );
    }
    if media != "application/json" {
        return plain(
            StatusCode::BAD_REQUEST,
            format!("Error: Unsupported content-type: {media}"),
        );
    }
    let body: Bytes = match axum::body::to_bytes(req.into_body(), MAX_MESSAGE).await {
        Ok(body) => body,
        Err(_) => {
            return plain(
                StatusCode::BAD_REQUEST,
                "PayloadTooLargeError: request entity too large".into(),
            );
        }
    };
    let text = String::from_utf8_lossy(&body);
    let Ok(message) = serde_json::from_str::<RxJsonRpcMessage<RoleServer>>(&text) else {
        return plain(StatusCode::BAD_REQUEST, format!("Invalid message: {text}"));
    };
    if inbound.unbounded_send(message).is_err() {
        return plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SSE connection not established".into(),
        );
    }
    plain(StatusCode::ACCEPTED, "Accepted".into())
}

/// Removes the session when its stream is dropped (the client went away).
struct SessionGuard {
    bridge: Arc<Bridge>,
    id: String,
    cancel: CancellationToken,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.bridge.sessions().remove(&self.id);
    }
}

fn open_session(bridge: &Arc<Bridge>) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let (in_tx, in_rx) = unbounded::<RxJsonRpcMessage<RoleServer>>();
    let (out_tx, out_rx) = unbounded::<TxJsonRpcMessage<RoleServer>>();
    let cancel = CancellationToken::new();
    bridge.sessions().insert(
        id.clone(),
        Session {
            inbound: in_tx,
            cancel: cancel.clone(),
        },
    );

    let server = (bridge.make_server)();
    let first = server.start_sync();
    let ct = cancel.clone();
    tokio::spawn(async move {
        if let Ok(service) = server.clone().serve_with_ct((out_tx, in_rx), ct).await {
            server.run(service, first).await;
        } else {
            first.read.abort();
            eprintln!("MCP HTTP session transport error");
        }
    });

    let guard = SessionGuard {
        bridge: bridge.clone(),
        id: id.clone(),
        cancel,
    };
    let endpoint = futures_util::stream::once(async move {
        Ok::<_, std::convert::Infallible>(Bytes::from(format!(
            "event: endpoint\ndata: /messages?sessionId={id}\n\n"
        )))
    });
    let messages = out_rx.map(move |message| {
        // The closure owns the guard: dropping the stream ends the session.
        let _ = &guard;
        Ok(Bytes::from(format!(
            "event: message\ndata: {}\n\n",
            crate::v8_json::escape_lone_surrogates(
                &serde_json::to_string(&message).unwrap_or_default()
            )
        )))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache, no-transform")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(endpoint.chain(messages)))
        .unwrap_or_else(|_| respond(StatusCode::INTERNAL_SERVER_ERROR, "MCP request failed"))
}
