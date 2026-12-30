//! src/mcp/credential-transport.ts: the bridge's [`TrustedConnector`] for MCP
//! servers with an operator `credentialConnection`.
//!
//! - Streamable HTTP and SSE servers must be listed in the profile's
//!   `http.mcpServers` and live on its origin; every request goes through
//!   [`authenticated`] (origin, path prefix, methods, network, TLS pin,
//!   Login/Bearer/composite authentication), so a rotated entry is used on
//!   the next request and a revoked one fails it.
//! - A stdio server must match one `stdio` binding exactly (absolute command,
//!   arguments, absolute cwd, environment, no plugin or sandbox); the entry
//!   goes into the binding's `envName` of an isolated child environment.
//!
//! Every message and error the session reports is masked with each credential
//! variant it has used. [`BoundSession::check_access`] revalidates the profile,
//! the caller's ownership and the vault ACL for the calling agent before each
//! dispatch; a changed profile or a rotated stdio entry needs a reconnect.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use octipus_tools::ToolContext;
use octipus_tools::credential_redaction::{
    credential_variants, mask_credentials, redact_credential_data,
};
use octipus_tools::mcp_client::config::Server;
use octipus_tools::mcp_client::transport::{
    self, BoundSession, Event, Events, MAX_MESSAGE_BYTES, Said, StreamableSession, Transport,
    TrustedConnector,
};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{Caller, Profile, Secrets, authenticated, can_use, companions, resolve};
use crate::AppState;

/// Where the connector finds operator profiles and vault entries.
pub(crate) trait Source: Secrets {
    /// `readConnectionProfiles()`: the operator file only (vault API
    /// connections never bind an MCP server).
    fn profiles(&self) -> BoxFuture<'_, Result<Vec<Profile>, String>>;
}

/// The running server's operator file and vault.
struct Live(Arc<AppState>);

impl Live {
    fn native(&self) -> Result<&crate::pipeline::Native, String> {
        self.0
            .native
            .as_ref()
            .ok_or_else(|| "MCP credential connection requires the native database".to_owned())
    }
}

impl Secrets for Live {
    fn secret<'a>(
        &'a self,
        p: &'a Profile,
        c: &'a Caller,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move { self.native()?.secret(p, c, name).await })
    }

    fn login<'a>(
        &'a self,
        p: &'a Profile,
        c: &'a Caller,
        origin: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move { self.native()?.login(p, c, origin).await })
    }
}

impl Source for Live {
    fn profiles(&self) -> BoxFuture<'_, Result<Vec<Profile>, String>> {
        Box::pin(async move { super::operator_profiles(self.native()?).await })
    }
}

/// The connector the bridge uses for `credentialConnection` servers.
pub(crate) fn connector(state: Arc<AppState>) -> Arc<dyn TrustedConnector> {
    Arc::new(Connector(Arc::new(Live(state))))
}

pub(crate) struct Connector(pub(crate) Arc<dyn Source>);

const UNAVAILABLE: &str = "MCP credential connection is unavailable for this user/workspace";
const MISMATCH: &str =
    "MCP executable/arguments/cwd/environment do not match the trusted credential binding";

fn digest(text: &str) -> String {
    super::super::sha256_hex(text)
}

/// A profile's fingerprint: any operator edit changes it. Profiles hold
/// entry names, never values.
fn fingerprint(p: &Profile) -> String {
    digest(&format!("{p:?}"))
}

fn str_of<'a>(s: &'a Server, k: &str) -> Option<&'a str> {
    s.get(k).and_then(Value::as_str)
}

/// The variants each credential version used; every event is masked with all.
type Masks = Arc<Mutex<HashMap<String, Vec<String>>>>;

fn all_secrets(masks: &Masks) -> Vec<String> {
    masks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .flatten()
        .cloned()
        .collect()
}

/// Forward the inner transport's events, masked; a message that is not
/// JSON is withheld.
fn forward(mut inner: mpsc::UnboundedReceiver<Event>, outer: Events, masks: Masks) {
    tokio::spawn(async move {
        while let Some(event) = inner.recv().await {
            let secrets = all_secrets(&masks);
            let masked = |text: &str| mask_credentials(text, &credential_variants(&secrets));
            let event = match event {
                Event::Message(m) => match serde_json::from_str::<Value>(&m) {
                    Ok(v) => Event::Message(redact_credential_data(&v, &secrets).to_string()),
                    Err(_) => Event::Error(
                        "MCP credential response could not be safely decoded".to_owned(),
                    ),
                },
                Event::Error(e) => Event::Error(masked(&e)),
                Event::Reported(said) => Event::Reported(Said {
                    text: masked(&said.text),
                    new: masked(&said.new),
                }),
                Event::Failed { id, error } => Event::Failed {
                    id,
                    error: masked(&error),
                },
                Event::Close => {
                    let _ = outer.send(Event::Close);
                    break;
                }
            };
            if outer.send(event).is_err() {
                break;
            }
        }
    });
}

/// The origin-relative path of an endpoint on the profile's origin.
fn on_origin(raw: Option<&str>, origin: &str) -> Result<String, String> {
    let url = raw
        .filter(|r| !r.is_empty())
        .and_then(|r| url::Url::parse(r).ok())
        .filter(|u| u.origin().ascii_serialization() == origin)
        .ok_or("MCP endpoint does not match its credential connection origin")?;
    Ok(match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    })
}

fn string_map(v: Option<&Value>) -> Vec<(String, String)> {
    v.and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// An HTTP-bound session's outbound side.
struct Remote {
    source: Arc<dyn Source>,
    profile: Profile,
    caller: Caller,
    /// `(url for messages, origin-relative path)` of the POST endpoint.
    post: (String, String),
    sse: bool,
    headers: Vec<(String, String)>,
    timeout: Duration,
    events: Events,
    masks: Masks,
    cancel: CancellationToken,
    session: StreamableSession,
}

impl Remote {
    async fn request(
        &self,
        path: &str,
        method: &str,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Response, String> {
        let authed = authenticated(
            &*self.source,
            &self.profile,
            &self.caller,
            path,
            method,
            headers,
            body,
        )
        .await?;
        self.masks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(authed.version, authed.secrets);
        Ok(authed.response)
    }

    fn post(self: &Arc<Self>, message: String) {
        if self.cancel.is_cancelled() {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let undelivered = |e| transport::undelivered(&message, e);
            let (url, path) = &this.post;
            let mut headers = this.headers.clone();
            headers.push(("content-type".into(), "application/json".into()));
            if !this.sse {
                this.session.headers(&mut headers);
                headers.push((
                    "accept".into(),
                    "application/json, text/event-stream".into(),
                ));
            }
            let post = async {
                let initializes = transport::initializes_session(&message);
                let response = tokio::time::timeout(
                    this.timeout,
                    this.request(path, "POST", headers, Some(message.clone().into_bytes())),
                )
                .await
                .map_err(|_| "The operation was aborted due to timeout".to_owned())
                .and_then(|r| r)
                .map_err(|e| format!("MCP POST to {} failed: {e}", transport::place(url)))?;
                if this.sse {
                    return Ok(());
                }
                this.session.initialize(initializes, &response);
                transport::deliver_post(url, response, MAX_MESSAGE_BYTES, &this.events).await
            };
            tokio::select! {
                () = this.cancel.cancelled() => {}
                outcome = post => if let Err(e) = outcome { let _ = this.events.send(undelivered(e)); },
            }
        });
    }

    fn listen(self: &Arc<Self>, path: String) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let listen = async {
                let response = this
                    .request(&path, "GET", this.headers.clone(), None)
                    .await?;
                transport::deliver_sse(response, MAX_MESSAGE_BYTES, &this.events).await
            };
            tokio::select! {
                () = this.cancel.cancelled() => {}
                outcome = listen => if let Err(e) = outcome { let _ = this.events.send(Event::Error(e)); },
            }
        });
    }
}

enum Inner {
    Stdio(Transport),
    Remote(Arc<Remote>),
}

struct Session {
    source: Arc<dyn Source>,
    profile_id: String,
    profile_digest: String,
    /// stdio: the digest of the entry the child was started with.
    secret_digest: Option<String>,
    inner: Inner,
}

impl BoundSession for Session {
    /// `assertCredentialConnectionAccess`.
    fn check_access<'a>(&'a self, context: &'a ToolContext) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if context.in_space {
                return Err(UNAVAILABLE.into());
            }
            let profiles = self.source.profiles().await?;
            let p = profiles
                .iter()
                .find(|p| p.id == self.profile_id)
                .filter(|p| can_use(p, &context.user_id, context.workspace_id.as_deref()))
                .ok_or(UNAVAILABLE)?;
            if fingerprint(p) != self.profile_digest {
                return Err(
                    "MCP credential connection configuration changed; reconnect this server".into(),
                );
            }
            // The vault's tool and agent ACL, judged for the calling agent.
            let caller = Caller {
                user: context.user_id.clone(),
                workspace: context.workspace_id.clone(),
                tool: "mcp",
                agent: context.agent_id.clone(),
                trusted_mcp_transport: false,
            };
            let current = resolve(&*self.source, p, &caller, &p.credential).await?;
            if let (Inner::Remote(_), Some(h)) = (&self.inner, &p.http) {
                for name in companions(h) {
                    if name != p.credential {
                        resolve(&*self.source, p, &caller, &name).await?;
                    }
                }
            }
            if self
                .secret_digest
                .as_ref()
                .is_some_and(|d| *d != digest(&current))
            {
                return Err("MCP stdio credential rotated; reconnect this trusted server".into());
            }
            Ok(())
        })
    }

    fn send(&self, message: String) -> Result<(), String> {
        match &self.inner {
            Inner::Stdio(t) => t.send(message),
            Inner::Remote(r) => {
                r.post(message);
                Ok(())
            }
        }
    }

    fn close(&self, grace: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            match &self.inner {
                Inner::Stdio(t) => t.close_and_wait(grace).await,
                Inner::Remote(r) => {
                    r.cancel.cancel();
                    let _ = r.events.send(Event::Close);
                }
            }
        })
    }
}

impl TrustedConnector for Connector {
    fn open<'a>(
        &'a self,
        server: &'a Server,
        events: Events,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundSession>, String>> {
        Box::pin(async move {
            tokio::select! {
                () = cancellation.cancelled() => Err("MCP connection was cancelled".into()),
                session = open(Arc::clone(&self.0), server, events, cancellation.child_token()) => session,
            }
        })
    }
}

/// `createCredentialTransport`. The child is spawned (or the SSE stream
/// opened) only after every check, with no await after it.
#[allow(clippy::too_many_lines)] // one Node function, every binding check
async fn open(
    source: Arc<dyn Source>,
    server: &Server,
    events: Events,
    cancel: CancellationToken,
) -> Result<Arc<dyn BoundSession>, String> {
    let id = str_of(server, "id").unwrap_or_default();
    let wanted = str_of(server, "credentialConnection").unwrap_or_default();
    let p = source
        .profiles()
        .await?
        .into_iter()
        .find(|p| p.id == wanted)
        .ok_or("MCP credential connection is not configured")?;
    let caller = Caller {
        user: p.user_id.clone(),
        workspace: p.workspace_id.clone(),
        tool: "mcp",
        agent: format!("mcp:{id}"),
        trusted_mcp_transport: true,
    };
    let kind = str_of(server, "transport");
    let remote = matches!(kind, Some("sse" | "streamable-http"));
    let binding = p.stdio.iter().find(|b| {
        b.server_id == id
            && Some(b.command.as_str()) == str_of(server, "command")
            && server
                .get("args")
                .map_or(Ok(vec![]), |a| {
                    serde_json::from_value::<Vec<String>>(a.clone())
                })
                .is_ok_and(|a| a == b.args)
    });
    let mut endpoints = (String::new(), None);
    if remote {
        let h = p
            .http
            .as_ref()
            .filter(|h| h.mcp_servers.iter().any(|s| s == id))
            .ok_or("MCP server is not bound to this HTTP credential connection")?;
        let sse = on_origin(str_of(server, "sseUrl"), &h.origin)?;
        endpoints = if kind == Some("sse") {
            (on_origin(str_of(server, "postUrl"), &h.origin)?, Some(sse))
        } else {
            (sse, None)
        };
    } else {
        let b = binding.ok_or(MISMATCH)?;
        let env: Option<Map<String, Value>> = match server.get("env") {
            None | Some(Value::Null) => Some(Map::new()),
            Some(Value::Object(m)) => Some(m.clone()),
            Some(_) => None,
        };
        let same_env = env.is_some_and(|m| {
            m.len() == b.env.len()
                && b.env
                    .iter()
                    .all(|(k, v)| m.get(k).and_then(Value::as_str) == Some(v.as_str()))
        });
        let abs = |s: &str| std::path::Path::new(s).is_absolute();
        if server.get("plugin").is_some_and(octipus_models::js::truthy)
            || server.get("sandbox").is_some_and(|s| !s.is_null())
            || !abs(&b.command)
            || !abs(&b.cwd)
            || server
                .get("cwd")
                .is_some_and(|c| !c.is_null() && c.as_str() != Some(b.cwd.as_str()))
            || !same_env
        {
            return Err(MISMATCH.into());
        }
    }
    let initial = resolve(&*source, &p, &caller, &p.credential).await?;
    let profile_digest = fingerprint(&p);
    let masks: Masks = Arc::new(Mutex::new(HashMap::from([(
        "initial".to_owned(),
        vec![initial.clone()],
    )])));
    let (itx, irx) = mpsc::unbounded_channel();
    if remote {
        let base = str_of(
            server,
            if endpoints.1.is_some() {
                "postUrl"
            } else {
                "sseUrl"
            },
        )
        .unwrap_or_default()
        .to_owned();
        let timeout = server
            .get("requestTimeoutMs")
            .and_then(Value::as_u64)
            .map_or(Duration::from_secs(30), Duration::from_millis);
        let r = Arc::new(Remote {
            source: Arc::clone(&source),
            profile: p.clone(),
            caller,
            post: (base, endpoints.0),
            sse: endpoints.1.is_some(),
            headers: string_map(server.get("headers")),
            timeout,
            events: itx,
            masks: Arc::clone(&masks),
            cancel,
            session: StreamableSession::default(),
        });
        forward(irx, events, masks);
        if let Some(path) = endpoints.1 {
            r.listen(path);
        }
        return Ok(Arc::new(Session {
            source,
            profile_id: p.id.clone(),
            profile_digest,
            secret_digest: None,
            inner: Inner::Remote(r),
        }));
    }
    let b = binding.ok_or(MISMATCH)?;
    if initial.contains('\0') {
        return Err("MCP environment credential contains unsupported control data".into());
    }
    let secret_digest = Some(digest(&initial));
    let mut env: Map<String, Value> = b.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    env.insert(b.env_name.clone(), json!(initial));
    let child = json!({
        "command": b.command,
        "args": b.args,
        "env": env,
        "cwd": b.cwd,
        "isolatedEnv": true,
        "stderrAsError": server.get("stderrAsError").cloned().unwrap_or(Value::Null),
    });
    let Value::Object(child) = child else {
        return Err(MISMATCH.into());
    };
    let inner = Transport::start(&child, itx, None)?;
    forward(irx, events, masks);
    Ok(Arc::new(Session {
        source,
        profile_id: p.id.clone(),
        profile_digest,
        secret_digest,
        inner: Inner::Stdio(inner),
    }))
}

#[cfg(test)]
mod tests;
