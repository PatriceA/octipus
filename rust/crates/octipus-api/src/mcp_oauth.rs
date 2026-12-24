//! Sign-in to remote MCP servers with OAuth, as the MCP authorization
//! specification describes it: discovery ([`discovery`]), a client id
//! (entered, registered or the address of a client document), the
//! authorization code with PKCE, and tokens that are renewed while the server
//! is in use.
//!
//! A server has one connection, like its other settings, and administrators
//! make it. Everything secret is one encrypted vault entry of the install,
//! `mcp_oauth_<server id>`; its metadata says for which address the server is
//! signed in, so the page needs no decryption. A changed address gets no token.

mod discovery;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use octipus_security::crypto::{base64url, random_bytes};
use octipus_security::vault::VaultKeyRow;
use octipus_tools::mcp_client::config::Server;
use octipus_tools::mcp_client::transport::{Bearer, BoundSession, Events, TrustedConnector};
use octipus_tools::mcp_client::{bridge, circuit_breaker};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::AppState;
use crate::pipeline::{Failure, Native};
use crate::routes::{oauth_rest, vault};
use discovery::{Answer, Guard, SignIn};

/// The owner of the entries: the install.
const SYSTEM: &str = "system";
const PREFIX: &str = "mcp_oauth_";
/// How long a person has to finish a sign-in.
const STATE_SECONDS: i64 = 600;
/// A token is renewed at most this long before its end.
const EARLY_MS: i64 = 60_000;
/// Starts the path segment of a service's callback; see [`segment`].
pub(crate) const SEGMENT: &str = "mcp_";

const OTHER_SERVICE: &str =
    "The answer does not come from the sign-in service of this server. Start again.";
const SIGN_IN_AGAIN: &str = "The sign-in of this server has ended. Sign in again on the MCP page.";

/// The callback path segment of a sign-in service. Each service gets its own,
/// so the answer of one is never taken for that of another, also when it does
/// not name itself (RFC 9700 §4.4).
fn segment(issuer: &str) -> String {
    let hash = octipus_security::crypto::sha256_hex(issuer.as_bytes());
    format!("{SEGMENT}{}", &hash[..12])
}

/// Where the service of `segment` sends people back.
pub(crate) fn callback(base: &str, segment: &str) -> String {
    format!("{base}/api/auth/oauth/{segment}/callback")
}

/// Octipus described as an OAuth client, for the service of `segment`.
pub(crate) fn client_document(base: &str, segment: &str) -> String {
    format!("{base}/api/auth/oauth/{segment}/client.json")
}

/// Where to send the person.
pub(crate) struct Started {
    pub(crate) url: String,
    pub(crate) redirect: String,
}

/// Why a sign-in did not start.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) message: String,
    /// A client id entered by hand would help; it has to allow `redirect`.
    pub(crate) needs_client: bool,
    pub(crate) redirect: Option<String>,
}

impl From<String> for Refused {
    fn from(message: String) -> Self {
        Self {
            message,
            needs_client: false,
            redirect: None,
        }
    }
}

impl From<Failure> for Refused {
    fn from(e: Failure) -> Self {
        e.to_string().into()
    }
}

/// What an administrator can enter for services without registration.
#[derive(Default)]
pub(crate) struct Entered {
    pub(crate) client_id: Option<String>,
    pub(crate) client_secret: Option<String>,
    pub(crate) scope: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Client {
    /// The service it belongs to; it is never used at another one.
    issuer: String,
    id: String,
    secret: Option<String>,
    /// `none`, `client_secret_basic` or `client_secret_post`.
    method: String,
    entered: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Tokens {
    access: String,
    refresh: Option<String>,
    expires_at: Option<i64>,
    /// From here on it is renewed; a tenth of a short life before its end.
    renew_at: Option<i64>,
}

impl Tokens {
    fn new(access: String, refresh: Option<String>, seconds: Option<i64>) -> Self {
        let now = chrono::Utc::now().timestamp_millis();
        let life = seconds.map(|s| s.max(0).saturating_mul(1000));
        Self {
            access,
            refresh,
            expires_at: life.map(|l| now.saturating_add(l)),
            renew_at: life.map(|l| now.saturating_add(l - EARLY_MS.min(l / 10))),
        }
    }

    fn before(at: Option<i64>) -> bool {
        at.is_none_or(|at| chrono::Utc::now().timestamp_millis() < at)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Connection {
    /// The configured address the tokens are for.
    server_url: String,
    /// The server is in the local network, so its service may be too.
    local: bool,
    resource: String,
    token_url: String,
    revoke_url: Option<String>,
    client: Client,
    /// Gone once the service refused to renew them.
    tokens: Option<Tokens>,
    /// What was asked for, and what of it an administrator entered.
    scope: Option<String>,
    entered_scope: Option<String>,
    /// Permissions the server asked for later, for the next sign-in.
    wanted: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    state: String,
    verifier: String,
    redirect: String,
    names_issuer: bool,
    connection: Connection,
}

/// The vault entry. A sign-in in progress does not disturb the current one.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Entry {
    current: Option<Connection>,
    pending: Option<Pending>,
}

/// One change of a server's entry at a time, because a refresh token often
/// works once. It holds the entry while the database could not store it.
type Lock = Arc<tokio::sync::Mutex<Option<Entry>>>;

fn lock_of(id: &str) -> Lock {
    static LOCKS: LazyLock<Mutex<HashMap<String, Lock>>> = LazyLock::new(Mutex::default);
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(locks.entry(id.to_owned()).or_default())
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

async fn row_id(native: &Native, id: &str) -> Result<Option<String>, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT id::text FROM vault WHERE name = $1 AND user_id = $2 AND scope = 'system' AND is_active
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(format!("{PREFIX}{id}"))
    .bind(SYSTEM)
    .fetch_optional(&native.db)
    .await?)
}

async fn load(native: &Native, id: &str) -> Result<Entry, Failure> {
    let Some(row) = row_id(native, id).await? else {
        return Ok(Entry::default());
    };
    let keys = native.vault_keys().await?;
    Ok(vault::get_by_id(&native.db, &keys, SYSTEM, &row)
        .await?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default())
}

async fn save(native: &Native, id: &str, entry: &Entry) -> Result<(), Failure> {
    let row = row_id(native, id).await?;
    if entry.current.is_none() && entry.pending.is_none() {
        if let Some(row) = row {
            oauth_rest::deactivate(&native.db, SYSTEM, &row).await?;
        }
        return Ok(());
    }
    let keys = native.vault_keys().await?;
    let text = serde_json::to_string(entry).map_err(|e| Failure::internal(e.to_string()))?;
    let row = if let Some(row) = row {
        let owner = VaultKeyRow {
            scope: SYSTEM,
            user_id: SYSTEM,
            workspace_id: None,
        };
        let sealed = vault::sealed(&keys, owner, &text, true)?;
        let none = [None, None, None];
        let expires = vault::Expiry::Unset;
        vault::update_row(&native.db, SYSTEM, &row, Some(sealed), None, none, expires).await?;
        row
    } else {
        let to = vault::Owner {
            user: SYSTEM,
            scope: SYSTEM,
            workspace: None,
        };
        // No tool and no agent has this name, so only this module reads it.
        let lists = [
            Some(vec!["oauth".into()]),
            Some(vec!["mcp-sign-in".into()]),
            Some(vec!["mcp-sign-in".into()]),
        ];
        vault::store(
            &native.db,
            &keys,
            to,
            &format!("{PREFIX}{id}"),
            &text,
            "oauth_token",
            Some("Sign-in of an MCP server, managed on the MCP page"),
            lists,
            vault::Expiry::Unset,
        )
        .await?
        .and_then(|row| row.get("id").and_then(Value::as_str).map(str::to_owned))
        .ok_or_else(|| Failure::internal("the sign-in could not be stored"))?
    };
    let metadata = entry.current.as_ref().map_or_else(
        || json!({}),
        |c| {
            let state = match (&c.tokens, &c.wanted) {
                (None, _) => "ended",
                (Some(_), Some(_)) => "more",
                (Some(_), None) => "active",
            };
            json!({ "mcpOauth": { "url": c.server_url, "state": state } })
        },
    );
    sqlx::query("UPDATE vault SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(row)
        .bind(metadata.to_string())
        .execute(&native.db)
        .await?;
    Ok(())
}

/// The servers with a sign-in: id → (address, state). The state is `active`,
/// `more` (the server wants more permissions) or `ended` (not renewed any more).
pub(crate) async fn signed_in(
    state: &AppState,
) -> Result<HashMap<String, (String, String)>, Failure> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT name, metadata->'mcpOauth'->>'url', metadata->'mcpOauth'->>'state'
         FROM vault WHERE user_id = $1 AND scope = 'system' AND is_active
           AND starts_with(name, $2) AND metadata ? 'mcpOauth' ORDER BY created_at",
    )
    .bind(SYSTEM)
    .bind(PREFIX)
    .fetch_all(&native(state)?.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, url, state)| (name[PREFIX.len()..].to_owned(), (url, state)))
        .collect())
}

/// Load what [`lock_of`] keeps, else the stored entry.
async fn current(native: &Native, id: &str, unsaved: Option<&Entry>) -> Result<Entry, Failure> {
    match unsaved {
        Some(entry) => Ok(entry.clone()),
        None => load(native, id).await,
    }
}

fn text_of<'a>(server: &'a Server, key: &str) -> &'a str {
    server.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The address of a remote server that a token may be sent to.
fn remote(server: &Server) -> Result<Url, String> {
    let transport = text_of(server, "transport");
    if !matches!(transport, "sse" | "streamable-http") {
        return Err("Only remote MCP servers have a sign-in.".into());
    }
    let parse =
        |key| Url::parse(text_of(server, key)).map_err(|_| "The server address is not valid.");
    let url = parse("sseUrl")?;
    if transport == "sse" && parse("postUrl")?.origin() != url.origin() {
        return Err("The two addresses of this server are on different hosts, so a sign-in for one must not be sent to the other.".into());
    }
    Ok(url)
}

/// How a client with a secret authenticates (RFC 8414: basic when unsaid).
fn with_secret(methods: &[String]) -> &'static str {
    let has = |m: &str| methods.iter().any(|x| x == m);
    if !has("client_secret_basic") && has("client_secret_post") {
        "client_secret_post"
    } else {
        "client_secret_basic"
    }
}

fn reason(answer: &Answer) -> String {
    let code = answer.text("error").unwrap_or_default();
    let text = answer.text("error_description").unwrap_or(code);
    if text.is_empty() {
        format!("status {}", answer.status)
    } else {
        text.chars().take(300).collect()
    }
}

/// Dynamic client registration (RFC 7591).
async fn register(
    guard: &Guard,
    url: &str,
    sign_in: &SignIn,
    redirect: &str,
    scope: Option<&str>,
) -> Result<Client, Refused> {
    let public = sign_in.methods.is_empty() || sign_in.methods.iter().any(|m| m == "none");
    let method = if public {
        "none"
    } else {
        with_secret(&sign_in.methods)
    };
    let mut body = client_description(redirect, method);
    if let Some(scope) = scope {
        body["scope"] = scope.into();
    }
    let headers = [
        ("content-type", "application/json"),
        ("accept", "application/json"),
    ];
    let answer = guard
        .send("POST", url, &headers, Some(body.to_string()))
        .await?;
    let Some(id) = answer.text("client_id").filter(|_| answer.ok()) else {
        let why = reason(&answer);
        let message = if answer.text("error") == Some("invalid_redirect_uri") {
            format!(
                "The sign-in service does not accept the address it would send you back to ({redirect}): {why}. Set the public address of Octipus (oauth.publicUrl) to an https address, or enter a client ID that allows this one."
            )
        } else {
            format!("The sign-in service refused to register Octipus: {why}. Enter a client ID.")
        };
        return Err(Refused {
            message,
            needs_client: true,
            redirect: Some(redirect.to_owned()),
        });
    };
    let secret = answer.text("client_secret").map(str::to_owned);
    let method = match (&secret, answer.text("token_endpoint_auth_method")) {
        (None, _) => "none",
        (Some(_), Some("client_secret_post")) => "client_secret_post",
        (Some(_), Some("client_secret_basic")) => "client_secret_basic",
        (Some(_), _) => with_secret(&sign_in.methods),
    };
    Ok(Client {
        issuer: sign_in.issuer.clone(),
        id: id.to_owned(),
        secret,
        method: method.to_owned(),
        entered: false,
    })
}

/// What Octipus says about itself as a client.
pub(crate) fn client_description(redirect: &str, method: &str) -> Value {
    json!({
        "client_name": "Octipus",
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": method,
        "application_type": if redirect.starts_with("https:") { "web" } else { "native" },
    })
}

/// The client to sign in with. The specification prefers the client document
/// to registration; here it is last, because the service must be able to read
/// it from Octipus, and many installs are not reachable from outside.
async fn client_for(
    guard: &Guard,
    sign_in: &SignIn,
    base: &str,
    documents: bool,
    entered: &Entered,
    known: &Entry,
    scope: Option<&str>,
) -> Result<Client, Refused> {
    if let Some(id) = &entered.client_id {
        let method = match entered.client_secret {
            Some(_) => with_secret(&sign_in.methods),
            None => "none",
        };
        return Ok(Client {
            issuer: sign_in.issuer.clone(),
            id: id.clone(),
            secret: entered.client_secret.clone(),
            method: method.into(),
            entered: true,
        });
    }
    // Only one that has worked: a mistyped one must not come back.
    if let Some(client) = known
        .current
        .iter()
        .map(|c| &c.client)
        .find(|c| c.entered && c.issuer == sign_in.issuer)
    {
        return Ok(client.clone());
    }
    let segment = segment(&sign_in.issuer);
    let redirect = callback(base, &segment);
    if let Some(url) = &sign_in.register {
        return register(guard, url, sign_in, &redirect, scope).await;
    }
    if documents && sign_in.client_documents {
        return Ok(Client {
            issuer: sign_in.issuer.clone(),
            id: client_document(base, &segment),
            secret: None,
            method: "none".into(),
            entered: false,
        });
    }
    Err(Refused {
        message: "This sign-in service does not register Octipus by itself. Create a client (often called OAuth app) there and enter its client ID.".into(),
        needs_client: true,
        redirect: Some(redirect),
    })
}

fn union(a: Option<&str>, b: Option<&str>) -> Option<String> {
    let mut all: Vec<&str> = Vec::new();
    for scope in [a, b].into_iter().flatten().flat_map(str::split_whitespace) {
        if !all.contains(&scope) {
            all.push(scope);
        }
    }
    (!all.is_empty()).then(|| all.join(" "))
}

/// Start a sign-in: the address to send the person to. `base` is where the
/// service sends them back, `documents` whether it can also read Octipus's
/// client document there, `binding` the browser that must finish it.
pub(crate) async fn start(
    state: &AppState,
    server: &Server,
    entered: &Entered,
    base: &str,
    documents: bool,
    binding: &str,
) -> Result<Started, Refused> {
    let native = native(state)?;
    let id = text_of(server, "id");
    let url = remote(server)?;
    let guard = Guard::of(&url).await;
    guard.check(url.as_str()).map_err(|_| {
        "This server has a plain http address outside your network, where others could read the access token. Use its https address.".to_owned()
    })?;
    let sign_in = discovery::discover(&guard, &url, text_of(server, "transport") == "sse").await?;
    let lock = lock_of(id);
    let mut unsaved = lock.lock().await;
    // One that cannot be read any more is replaced.
    let mut entry = current(native, id, unsaved.as_ref())
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(id, %e, "The stored MCP sign-in cannot be read");
            Entry::default()
        });
    let address = text_of(server, "sseUrl");
    let before = entry.current.as_ref().filter(|c| c.server_url == address);
    let entered_scope = entered
        .scope
        .clone()
        .or_else(|| before.and_then(|c| c.entered_scope.clone()));
    let scope = union(
        entered_scope.as_deref().or(sign_in.scope.as_deref()),
        before.and_then(|c| c.wanted.as_deref()),
    );
    let client = client_for(
        &guard,
        &sign_in,
        base,
        documents,
        entered,
        &entry,
        scope.as_deref(),
    )
    .await?;
    let random = || {
        random_bytes::<32>()
            .map(|b| base64url(&b))
            .map_err(|e| Refused::from(e.to_string()))
    };
    let (key, verifier) = (random()?, random()?);
    let redirect = callback(base, &segment(&sign_in.issuer));
    let mut to = guard.check(&sign_in.authorize)?;
    {
        let challenge = base64url(&<sha2::Sha256 as sha2::Digest>::digest(verifier.as_bytes()));
        let mut query = to.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &client.id)
            .append_pair("redirect_uri", &redirect)
            .append_pair("state", &key)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &sign_in.resource);
        if let Some(scope) = &scope {
            query.append_pair("scope", scope);
            // `OpenID` Connect gives `offline_access` only after a consent.
            if scope.split(' ').any(|s| s == "offline_access") {
                query.append_pair("prompt", "consent");
            }
        }
    }
    entry.pending = Some(Pending {
        state: key.clone(),
        verifier,
        redirect: redirect.clone(),
        names_issuer: sign_in.names_issuer,
        connection: Connection {
            server_url: address.to_owned(),
            local: guard.local(),
            resource: sign_in.resource,
            token_url: sign_in.token,
            revoke_url: sign_in.revoke,
            client,
            tokens: None,
            scope,
            entered_scope,
            wanted: None,
        },
    });
    save(native, id, &entry).await?;
    *unsaved = None;
    let data = json!({ "provider": "mcp", "serverId": id, "browserBinding": binding });
    octipus_db::kv::set(
        &native.db,
        &format!("oauth:state:{key}"),
        &data.to_string(),
        STATE_SECONDS,
    )
    .await
    .map_err(|e| Refused::from(e.to_string()))?;
    Ok(Started {
        url: to.to_string(),
        redirect,
    })
}

/// What the sign-in service sent back with the person.
#[derive(Default)]
pub(crate) struct Returned {
    pub(crate) code: Option<String>,
    pub(crate) state: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) issuer: Option<String>,
}

/// RFC 9207: the answer comes from the service the person was sent to.
fn check_issuer(pending: &Pending, issuer: Option<&str>) -> Result<(), String> {
    match issuer {
        Some(named) if named == pending.connection.client.issuer => Ok(()),
        None if !pending.names_issuer => Ok(()),
        _ => Err(OTHER_SERVICE.into()),
    }
}

/// A finished sign-in: the server's name, and why it is not connected.
pub(crate) struct Finished {
    pub(crate) name: String,
    pub(crate) problem: Option<String>,
}

/// Finish a sign-in at the callback of `segment` and connect the server.
pub(crate) async fn finish(
    state: Arc<AppState>,
    segment: String,
    returned: Returned,
    browser: Option<String>,
) -> Result<Finished, String> {
    // The code works once, so a closed window must not cut this off.
    tokio::spawn(async move { exchange(&state, &segment, returned, browser.as_deref()).await })
        .await
        .map_err(|_| "The sign-in failed. Start it again on the MCP page.".to_owned())?
}

async fn exchange(
    state: &AppState,
    segment: &str,
    returned: Returned,
    browser: Option<&str>,
) -> Result<Finished, String> {
    const EXPIRED: &str = "This sign-in is no longer valid. Start it again on the MCP page.";
    let native = native(state).map_err(|e| e.to_string())?;
    let key = returned.state.as_deref().unwrap_or_default();
    let data = octipus_db::kv::take(&native.db, &format!("oauth:state:{key}"))
        .await
        .map_err(|e| e.to_string())?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|data| data["provider"] == "mcp")
        .ok_or(EXPIRED)?;
    if !oauth_rest::same_browser(data["browserBinding"].as_str().unwrap_or_default(), browser) {
        return Err("This sign-in ended in another browser, or at another address of Octipus, than it started. Start it again on the MCP page.".into());
    }
    let id = data["serverId"].as_str().unwrap_or_default().to_owned();
    {
        let lock = lock_of(&id);
        let mut unsaved = lock.lock().await;
        let mut entry = current(native, &id, unsaved.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        let pending = entry
            .pending
            .take()
            .filter(|p| p.state == key)
            .ok_or(EXPIRED)?;
        if !pending.redirect.ends_with(&callback("", segment)) {
            return Err(OTHER_SERVICE.into());
        }
        check_issuer(&pending, returned.issuer.as_deref())?;
        if let Some(error) = &returned.error {
            let why = returned.description.as_ref().unwrap_or(error);
            return Err(format!("The sign-in service refused: {why}"));
        }
        let code = returned.code.ok_or("The sign-in service sent no code.")?;
        let mut connection = pending.connection;
        let tokens = request_tokens(
            &connection,
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &pending.redirect),
                ("code_verifier", &pending.verifier),
            ],
        )
        .await
        .map_err(|e| e.message)?;
        connection.tokens = Some(tokens);
        entry.current = Some(connection);
        save(native, &id, &entry).await.map_err(|e| e.to_string())?;
        *unsaved = None;
    }
    Ok(reconnect(&id).await)
}

/// Open the server's connection anew, with its new token.
async fn reconnect(id: &str) -> Finished {
    let server = bridge()
        .server_configs()
        .into_iter()
        .filter_map(|s| s.as_object().cloned())
        .find(|s| text_of(s, "id") == id);
    let Some(server) = server else {
        return Finished {
            name: id.to_owned(),
            problem: Some("The server does not exist any more.".into()),
        };
    };
    let name = text_of(&server, "name").to_owned();
    if server.get("isEnabled") != Some(&Value::Bool(true)) {
        return Finished {
            name,
            problem: None,
        };
    }
    let id = id.to_owned();
    let work = tokio::spawn(async move {
        bridge().disconnect(&id).await;
        // Calls that failed for lack of a sign-in say nothing about the server.
        circuit_breaker().reset(&id);
        bridge().connect(server).await.map(drop)
    });
    // A slow server continues in the background.
    let problem = match tokio::time::timeout(Duration::from_secs(10), work).await {
        Ok(Ok(Err(why))) => Some(why),
        _ => None,
    };
    Finished { name, problem }
}

struct TokenError {
    message: String,
    /// The service says that this sign-in is over. Any other failure, such as
    /// the error page of an outage, says nothing about it.
    ended: bool,
}

/// A request to the token endpoint, with the client's authentication.
async fn request_tokens(
    connection: &Connection,
    params: &[(&str, &str)],
) -> Result<Tokens, TokenError> {
    let failed = |message: String| TokenError {
        message,
        ended: false,
    };
    let resource = [("resource", connection.resource.as_str())];
    let answer = post_form(
        connection,
        &connection.token_url,
        &[params, &resource].concat(),
    )
    .await
    .map_err(failed)?;
    let Some(access) = answer.text("access_token").filter(|_| answer.ok()) else {
        let code = answer.text("error").unwrap_or_default();
        let message = if code == "invalid_client" {
            "The sign-in service does not accept the client ID or its secret.".into()
        } else {
            format!("The sign-in service gave no access: {}", reason(&answer))
        };
        return Err(TokenError {
            message,
            ended: matches!(
                code,
                "invalid_grant" | "invalid_client" | "unauthorized_client"
            ),
        });
    };
    let seconds = answer.body["expires_in"]
        .as_i64()
        .or_else(|| answer.text("expires_in")?.parse().ok());
    let refresh = answer.text("refresh_token").map(str::to_owned);
    Ok(Tokens::new(access.to_owned(), refresh, seconds))
}

async fn post_form(
    connection: &Connection,
    url: &str,
    params: &[(&str, &str)],
) -> Result<Answer, String> {
    let client = &connection.client;
    let secret = client.secret.as_deref().unwrap_or_default();
    let encode = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let mut form = params.to_vec();
    let mut headers = vec![
        ("content-type", "application/x-www-form-urlencoded"),
        ("accept", "application/json"),
    ];
    let basic;
    if client.method == "client_secret_basic" {
        // RFC 6749 §2.3.1: both parts are form-encoded first.
        let pair = format!("{}:{}", encode(&client.id), encode(secret));
        basic = format!(
            "Basic {}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pair)
        );
        headers.push(("authorization", &basic));
    } else {
        form.push(("client_id", &client.id));
        if client.method == "client_secret_post" {
            form.push(("client_secret", secret));
        }
    }
    let body = form
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let guard = Guard::decided(connection.local);
    guard.send("POST", url, &headers, Some(body)).await
}

/// End the sign-in of a server: tell the service, delete the tokens.
pub(crate) async fn forget(state: &AppState, id: &str) -> Result<(), Failure> {
    let native = native(state)?;
    let lock = lock_of(id);
    let mut unsaved = lock.lock().await;
    // One that cannot be read any more is deleted all the same.
    let entry = current(native, id, unsaved.as_ref())
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(id, %e, "The stored MCP sign-in cannot be read, so it is not revoked");
            Entry::default()
        });
    save(native, id, &Entry::default()).await?;
    *unsaved = None;
    if let Some(connection) = &entry.current
        && let Some(url) = &connection.revoke_url
        && let Some(tokens) = &connection.tokens
    {
        let (token, hint) = match &tokens.refresh {
            Some(refresh) => (refresh, "refresh_token"),
            None => (&tokens.access, "access_token"),
        };
        let params = [("token", token.as_str()), ("token_type_hint", hint)];
        match post_form(connection, url, &params).await {
            Ok(answer) if answer.ok() => {}
            Ok(answer) => tracing::warn!(id, why = reason(&answer), "MCP sign-out not confirmed"),
            Err(why) => tracing::warn!(id, why, "MCP sign-out not confirmed"),
        }
    }
    Ok(())
}

/// The token source of one connection to a signed-in server.
struct Source {
    state: Arc<AppState>,
    id: String,
    url: String,
    /// Reading the vault is audited, so not for every message.
    cached: tokio::sync::Mutex<Option<Tokens>>,
}

/// The stored token of `id`, renewed when it is due or was `rejected`.
async fn renew(
    state: &AppState,
    id: &str,
    url: &str,
    rejected: Option<&str>,
) -> Result<Tokens, String> {
    let native = native(state).map_err(|e| e.to_string())?;
    let lock = lock_of(id);
    let mut unsaved = lock.lock().await;
    let mut entry = current(native, id, unsaved.as_ref())
        .await
        .map_err(|e| e.to_string())?;
    if unsaved.is_some() && save(native, id, &entry).await.is_ok() {
        *unsaved = None;
    }
    let connection = entry
        .current
        .as_mut()
        .filter(|c| c.server_url == url)
        .ok_or(SIGN_IN_AGAIN)?;
    let tokens = connection.tokens.clone().ok_or(SIGN_IN_AGAIN)?;
    let refused = rejected == Some(tokens.access.as_str());
    if !refused && Tokens::before(tokens.renew_at) {
        return Ok(tokens);
    }
    // Still good for the moment, if it cannot be renewed yet.
    let usable = !refused && Tokens::before(tokens.expires_at);
    let result = match &tokens.refresh {
        Some(refresh) => {
            let params = [
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
            ];
            request_tokens(connection, &params).await
        }
        None => Err(TokenError {
            message: "no refresh token".into(),
            ended: true,
        }),
    };
    let result = match result {
        Ok(mut new) => {
            new.refresh = new.refresh.or(tokens.refresh);
            connection.tokens = Some(new.clone());
            Ok(new)
        }
        Err(_) if usable => return Ok(tokens),
        Err(e) if e.ended => {
            tracing::warn!(server_id = id, why = e.message, "MCP sign-in ended");
            connection.tokens = None;
            Err(SIGN_IN_AGAIN.to_owned())
        }
        Err(e) => return Err(e.message),
    };
    // The old refresh token may be used up: keep the new one in any case.
    *unsaved = match save(native, id, &entry).await {
        Ok(()) => None,
        Err(e) => {
            tracing::error!(server_id = id, %e, "The renewed MCP sign-in is not stored yet");
            Some(entry)
        }
    };
    result
}

impl Source {
    async fn token(&self, rejected: Option<&str>) -> Result<String, String> {
        let mut cached = self.cached.lock().await;
        if let Some(tokens) = cached
            .as_ref()
            .filter(|t| Tokens::before(t.renew_at) && rejected != Some(t.access.as_str()))
        {
            return Ok(tokens.access.clone());
        }
        let (state, id, url) = (Arc::clone(&self.state), self.id.clone(), self.url.clone());
        let rejected = rejected.map(str::to_owned);
        // Its own task: a request that is cut off must not lose the new token.
        let renewed =
            tokio::spawn(async move { renew(&state, &id, &url, rejected.as_deref()).await })
                .await
                .map_err(|_| "The sign-in could not be renewed.".to_owned())?;
        match renewed {
            Ok(tokens) => Ok(cached.insert(tokens).access.clone()),
            Err(e) => {
                *cached = None;
                Err(e)
            }
        }
    }

    async fn insufficient(&self, challenge: &str) -> Option<String> {
        if discovery::challenge(challenge, "error").as_deref() != Some("insufficient_scope") {
            return None;
        }
        let asked = discovery::challenge(challenge, "scope");
        if let Some(asked) = &asked
            && let Err(e) = self.want(asked).await
        {
            tracing::warn!(server_id = self.id, %e, "MCP permission request not stored");
        }
        let which = asked.map(|s| format!(" ({s})")).unwrap_or_default();
        Some(format!(
            "This needs more permissions{which} than the sign-in has. Sign in to the server again on the MCP page."
        ))
    }

    /// Keep what the server asked for, for the next sign-in.
    async fn want(&self, asked: &str) -> Result<(), Failure> {
        let native = native(&self.state)?;
        let lock = lock_of(&self.id);
        let mut unsaved = lock.lock().await;
        let mut entry = current(native, &self.id, unsaved.as_ref()).await?;
        if let Some(connection) = entry.current.as_mut().filter(|c| c.server_url == self.url) {
            let before = union(connection.scope.as_deref(), connection.wanted.as_deref());
            connection.wanted = union(before.as_deref(), Some(asked));
            save(native, &self.id, &entry).await?;
            *unsaved = None;
        }
        Ok(())
    }
}

impl Bearer for Source {
    fn token<'a>(&'a self, rejected: Option<&'a str>) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(self.token(rejected))
    }

    fn insufficient<'a>(&'a self, challenge: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(self.insufficient(challenge))
    }
}

/// The bridge's connector: bound sessions as before, plus the token of a
/// signed-in server.
pub(crate) struct Connector {
    pub(crate) state: Arc<AppState>,
    pub(crate) bound: Arc<dyn TrustedConnector>,
}

impl TrustedConnector for Connector {
    fn open<'a>(
        &'a self,
        server: &'a Server,
        events: Events,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundSession>, String>> {
        self.bound.open(server, events, cancellation)
    }

    fn bearer<'a>(&'a self, server: &'a Server) -> BoxFuture<'a, Option<Arc<dyn Bearer>>> {
        Box::pin(async move {
            // A header that the administrator entered decides.
            if own_authorization(server) || remote(server).is_err() {
                return None;
            }
            let (id, url) = (text_of(server, "id"), text_of(server, "sseUrl"));
            let signed = signed_in(&self.state).await.unwrap_or_else(|e| {
                tracing::warn!(server_id = id, %e, "MCP sign-ins cannot be read");
                HashMap::new()
            });
            signed.get(id).filter(|(at, _)| at == url)?;
            Some(Arc::new(Source {
                state: Arc::clone(&self.state),
                id: id.to_owned(),
                url: url.to_owned(),
                cached: tokio::sync::Mutex::default(),
            }) as Arc<dyn Bearer>)
        })
    }
}

/// Whether the server's configuration has an `Authorization` header.
pub(crate) fn own_authorization(server: &Server) -> bool {
    server
        .get("headers")
        .and_then(Value::as_object)
        .is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case("authorization")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(names_issuer: bool) -> Pending {
        Pending {
            state: "s".into(),
            verifier: "v".into(),
            redirect: "r".into(),
            names_issuer,
            connection: Connection {
                server_url: "https://m.example/mcp".into(),
                local: false,
                resource: "https://m.example/mcp".into(),
                token_url: "https://a.example/token".into(),
                revoke_url: None,
                client: Client {
                    issuer: "https://a.example".into(),
                    id: "c".into(),
                    secret: None,
                    method: "none".into(),
                    entered: false,
                },
                tokens: None,
                scope: None,
                entered_scope: None,
                wanted: None,
            },
        }
    }

    #[test]
    fn an_answer_names_the_right_issuer_or_need_not_name_one() {
        for (announced, named, ok) in [
            (true, Some("https://a.example"), true),
            (true, Some("https://a.example/"), false),
            (true, None, false),
            (false, None, true),
            (false, Some("https://a.example"), true),
            (false, Some("https://b.example"), false),
        ] {
            assert_eq!(
                check_issuer(&pending(announced), named).is_ok(),
                ok,
                "{announced} {named:?}"
            );
        }
    }

    #[test]
    fn a_token_goes_to_one_host_only() {
        let server = |transport: &str, post: &str| {
            json!({ "transport": transport, "sseUrl": "https://m.example/sse", "postUrl": post })
                .as_object()
                .cloned()
                .unwrap_or_default()
        };
        assert!(remote(&server("streamable-http", "")).is_ok());
        assert!(remote(&server("sse", "https://m.example/messages")).is_ok());
        assert!(remote(&server("sse", "https://other.example/messages")).is_err());
        assert!(remote(&server("stdio", "")).is_err());
    }

    #[test]
    fn a_token_is_renewed_before_its_end_but_a_short_one_is_used() {
        let now = chrono::Utc::now().timestamp_millis();
        let token = |s| Tokens::new("a".into(), None, s);
        let long = token(Some(3600));
        assert!((3_539_000..=3_541_000).contains(&(long.renew_at.unwrap_or(0) - now)));
        assert!(Tokens::before(token(Some(10)).renew_at));
        assert!(!Tokens::before(token(Some(0)).expires_at));
        assert!(Tokens::before(token(Some(i64::MAX)).renew_at));
        assert!(Tokens::before(token(None).renew_at));
    }

    #[test]
    fn permissions_are_joined_without_repeats() {
        assert_eq!(union(Some("a b"), Some("b c")).as_deref(), Some("a b c"));
        assert_eq!(union(None, None), None);
    }
}
