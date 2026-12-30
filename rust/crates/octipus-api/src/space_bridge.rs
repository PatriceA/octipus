//! The MCP servers of shared spaces: their rows, and one live connection to
//! each. They have a [`Bridge`] of their own, so nothing that works with the
//! servers of the install (`mcp_call_tool`, `/api/mcp`, code mode, plugins,
//! app pages, monitors) can see or reach one. Only the settings routes
//! ([`crate::routes::space_connections`]), the agent's tools
//! ([`crate::tool_hosts::project_connections`]) and the approved changes
//! ([`crate::connection_changes`]) use this module.
//!
//! A connection is opened when it is first needed and only while it is usable
//! ([`Row::state`]). The row is read again for every use, so a pause, a new
//! address or a lost right counts at once. Once open it stays open for the
//! whole space; [`close`] and [`watch`] end it when its row no longer allows it.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use octipus_security::vault::{VaultCiphertext, VaultKeyRow};
use octipus_tools::ToolError;
use octipus_tools::mcp_client::rpc::{is_answer, is_refusal};
use octipus_tools::mcp_client::{Bridge, Connection, Status};
use octipus_tools::middleware::CREDENTIAL_REFUSAL;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use tokio_util::sync::CancellationToken;

use crate::AppState;

static BRIDGE: LazyLock<Arc<Bridge>> = LazyLock::new(|| Arc::new(Bridge::default()));

#[derive(Default)]
struct Gate {
    /// One open or close per connection at a time.
    one: tokio::sync::Mutex<()>,
    /// Ends every use that began before the last [`close`].
    stop: Mutex<CancellationToken>,
}

impl Gate {
    fn stop(&self) -> CancellationToken {
        let stop = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
        stop.child_token()
    }

    fn end_uses(&self) {
        let mut stop = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *stop).cancel();
    }
}

static GATES: LazyLock<Mutex<HashMap<String, Arc<Gate>>>> = LazyLock::new(Mutex::default);

/// For opening a connection and listing its tools, together.
const READY: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 60 });

/// Of one message. An answer is cut to a fraction of it for the model.
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// How often an open connection is checked against its row.
const WATCH: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

/// Whether the connection `c` of the workspace `w` may be used. Whoever set it
/// up must still be an administrator and an owner of the space: a program does
/// not go on running for somebody who may no longer start one.
const STATE: &str = "CASE
    WHEN w.archived_at IS NOT NULL THEN 'archived'
    WHEN c.paused_at IS NOT NULL THEN 'paused'
    WHEN NOT EXISTS (
      SELECT 1 FROM users u JOIN workspace_members m ON m.user_id = u.id
       WHERE u.id = c.set_up_by AND m.workspace_id = c.workspace_id AND m.role = 'owner'
         AND u.is_active AND u.is_admin AND u.kind = 'local') THEN 'orphaned'
    ELSE 'active' END";

#[derive(Clone, sqlx::FromRow)]
pub(crate) struct Row {
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    pub(crate) name: String,
    /// `stdio` or `http`.
    pub(crate) transport: String,
    pub(crate) protection_level: i16,
    pub(crate) call_timeout_seconds: i32,
    /// How long a proposed change can wait for an answer.
    pub(crate) change_ttl_hours: i32,
    revision: i32,
    /// Rises with every other program, address or login.
    pub(crate) endpoint_revision: i32,
    /// `active`, `paused`, `archived` (the space) or `orphaned` (whoever set
    /// it up is no longer administrator and owner).
    pub(crate) state: String,
}

impl Row {
    pub(crate) fn active(&self) -> bool {
        self.state == "active"
    }

    /// Why the connection cannot be used now.
    pub(crate) fn unusable(&self) -> Option<String> {
        let name = &self.name;
        Some(match self.state.as_str() {
            "active" => return None,
            "paused" => format!("The connection \"{name}\" is paused."),
            "archived" => "This space is archived.".to_owned(),
            _ => format!(
                "The connection \"{name}\" is off: whoever set it up is no longer an administrator and owner here. An administrator who is an owner has to set it up again."
            ),
        })
    }
}

/// Why something could not be done: `message` is for everyone in the space,
/// `detail` says what kind of trouble it is and can name the host, for whoever
/// may set it.
#[derive(Debug)]
pub(crate) struct Trouble {
    pub(crate) message: String,
    pub(crate) detail: Option<String>,
}

impl Trouble {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail: None,
        }
    }

    fn internal(context: &'static str, err: &dyn std::fmt::Display) -> Self {
        tracing::error!(%err, context, "space connection failed");
        Self::new("The connection cannot be used because of a problem in this Octipus.")
    }

    fn changed() -> Self {
        Self::new("The connection was paused, changed or removed meanwhile.")
    }

    /// What the bridge reported about `row`, open or opened with `config`.
    /// Its text is only passed on where it is the server's own answer.
    fn server(row: &Row, config: &Map<String, Value>, err: &str) -> Self {
        let name = &row.name;
        if is_answer(err) {
            return Self::new(format!("\"{name}\" answered: {err}"));
        }
        if err.starts_with(CREDENTIAL_REFUSAL) {
            return Self::new(format!(
                "Nothing was sent to \"{name}\": the arguments name a stored secret ({{{{secret:...}}}}). Stored secrets are not filled in for a connection. Ask without it."
            ));
        }
        if err.starts_with("MCP server circuit open") {
            return Self::new(format!(
                "\"{name}\" failed or did not answer several times in a row, so nobody can use it for about a minute. Try again after that."
            ));
        }
        if err.starts_with("MCP request timeout") {
            return Self::new(format!("\"{name}\" did not answer in time."));
        }
        Self {
            message: format!("\"{name}\" cannot be reached."),
            detail: Some(class(config, err)),
        }
    }
}

/// What kind of error `err` is, with the host at most: the rest of an address,
/// a program and its arguments can hold a login.
fn class(config: &Map<String, Value>, err: &str) -> String {
    if err.contains(" bytes in one message") {
        return "An answer was too large.".to_owned();
    }
    let host = config
        .get("sseUrl")
        .and_then(Value::as_str)
        .and_then(|address| url::Url::parse(address).ok())
        .and_then(|address| address.host_str().map(str::to_owned));
    let Some(host) = host else {
        return if err.ends_with(" ENOENT") {
            "The program was not found on the Octipus machine."
        } else if err.ends_with(" EACCES") {
            "Octipus may not run the program."
        } else {
            "The program could not be started, or it ended."
        }
        .to_owned();
    };
    let status = err
        .split_once(" failed (")
        .and_then(|(_, rest)| rest.split_once(')'))
        .and_then(|(status, _)| status.parse::<u16>().ok());
    match status {
        Some(status @ (401 | 403)) => format!("{host} refused the login (HTTP {status})."),
        Some(status) => format!("{host} answered with HTTP {status}."),
        None => format!("There is no connection to {host}."),
    }
}

/// The connections of a space, by name.
pub(crate) async fn rows(db: &PgPool, workspace: &str) -> Result<Vec<Row>, sqlx::Error> {
    select(
        db,
        "c.workspace_id = $1::uuid ORDER BY lower(c.name)",
        workspace,
    )
    .await
}

pub(crate) async fn row<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: &str,
) -> Result<Option<Row>, sqlx::Error> {
    Ok(select(db, "c.id = $1::uuid", id).await?.pop())
}

async fn select<'e>(
    db: impl sqlx::PgExecutor<'e>,
    filter: &str,
    key: &str,
) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT c.id::text, c.workspace_id::text, c.name, c.transport, c.protection_level,
                c.call_timeout_seconds, c.change_ttl_hours, c.revision, c.endpoint_revision, {STATE} AS state
           FROM space_connections c JOIN workspaces w ON w.id = c.workspace_id
          WHERE {filter}"
    )))
    .bind(key)
    .fetch_all(db)
    .await
}

/// The name of the vault row with the endpoint of connection `id`.
pub(crate) fn secret_name(id: &str) -> String {
    format!("connection:{id}")
}

/// The endpoint as it was entered: `{command, args, env}` or `{url, headers}`.
async fn endpoint(state: &AppState, row: &Row) -> Result<Map<String, Value>, Trouble> {
    let failed = |err: &dyn std::fmt::Display| Trouble::internal("read the endpoint", err);
    let db = state.db().map_err(|e| failed(&e))?;
    let found: Option<(String, String, String, String, i32)> = sqlx::query_as(
        "SELECT user_id, encrypted_value, encryption_iv, encryption_auth_tag, key_version
           FROM vault WHERE scope = 'space' AND workspace_id = $1::uuid AND is_active AND name = $2",
    )
    .bind(&row.workspace_id)
    .bind(secret_name(&row.id))
    .fetch_optional(db)
    .await
    .map_err(|e| failed(&e))?;
    let (user_id, encrypted_value, encryption_iv, encryption_auth_tag, key_version) =
        found.ok_or_else(|| failed(&"no endpoint is stored"))?;
    let keys = state
        .native
        .as_ref()
        .ok_or_else(|| failed(&"no database"))?
        .vault_keys()
        .await
        .map_err(|e| failed(&e))?;
    let plain = keys
        .decrypt_row(
            VaultKeyRow {
                scope: "space",
                user_id: &user_id,
                workspace_id: Some(&row.workspace_id),
            },
            &VaultCiphertext {
                encrypted_value,
                encryption_iv,
                encryption_auth_tag,
                key_version,
            },
        )
        .map_err(|e| failed(&e))?;
    serde_json::from_str(&plain.plaintext).map_err(|e| failed(&e))
}

/// The bridge's config of a connection.
fn server(row: &Row, endpoint: Map<String, Value>) -> Map<String, Value> {
    let mut server = endpoint;
    // The bridge's name for the address of either kind of remote server.
    if let Some(url) = server.remove("url") {
        server.insert("sseUrl".to_owned(), url);
    }
    let transport = if row.transport == "http" {
        "streamable-http"
    } else {
        "stdio"
    };
    for (key, value) in [
        ("id", json!(bridge_id(&row.id))),
        ("name", json!(row.name)),
        ("transport", json!(transport)),
        ("requestTimeoutMs", json!(row.call_timeout_seconds * 1000)),
        // [`READY`] ends the start as a whole.
        ("startTimeoutMs", json!(READY.as_millis())),
        ("revision", json!(row.revision)),
        // The program does not get this server's environment, and what it logs
        // is no answer. It does not start where this server's files are.
        ("isolatedEnv", json!(true)),
        ("stderrAsError", json!(false)),
        ("cwd", json!("/")),
        // Nobody in the space gets to see its login, also not from the server.
        ("maskLogins", json!(true)),
        // What was approved is what is sent, to the letter: 1.0 stays 1.0, and
        // the keys keep their order.
        ("exactNumbers", json!(true)),
        ("maxMessageBytes", json!(MAX_MESSAGE_BYTES)),
    ] {
        server.insert(key.to_owned(), value);
    }
    server
}

fn bridge_id(id: &str) -> String {
    format!("space:{id}")
}

fn gate(id: &str) -> Arc<Gate> {
    let mut gates = GATES.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(gates.entry(id.to_owned()).or_default())
}

/// `work`, unless the connection is closed meanwhile: then its caller does not
/// wait for the server.
async fn unless_closed<T>(
    stop: &CancellationToken,
    work: impl Future<Output = Result<T, Trouble>>,
) -> Result<T, Trouble> {
    tokio::select! {
        biased;
        () = stop.cancelled() => Err(Trouble::changed()),
        done = work => done,
    }
}

/// The connection `id` as its row says now, opened if it is not open, unless
/// `stop` ends that. In a task of its own: a caller that goes away must not
/// leave a program half started.
async fn connect(
    state: &Arc<AppState>,
    id: &str,
    stop: &CancellationToken,
) -> Result<(Row, Arc<Connection>), Trouble> {
    let (state, id, stop) = (Arc::clone(state), id.to_owned(), stop.clone());
    tokio::spawn(async move { connect_now(&state, &id, &stop).await })
        .await
        .map_err(|e| Trouble::internal("open the connection", &e))?
}

async fn connect_now(
    state: &AppState,
    id: &str,
    stop: &CancellationToken,
) -> Result<(Row, Arc<Connection>), Trouble> {
    let gate = gate(id);
    let _one = unless_closed(stop, async { Ok(gate.one.lock().await) }).await?;
    let failed = |err: &dyn std::fmt::Display| Trouble::internal("open the connection", err);
    let db = state.db().map_err(|e| failed(&e))?;
    let row = row(db, id)
        .await
        .map_err(|e| failed(&e))?
        .ok_or_else(|| Trouble::new("This connection no longer exists."))?;
    let key = bridge_id(id);
    if let Some(why) = row.unusable() {
        BRIDGE.disconnect(&key).await;
        return Err(Trouble::new(why));
    }
    if let Some(open) = BRIDGE.connection(&key) {
        if open.catalog().status == Status::Connected && is_current(&open, &row) {
            return Ok((row, open));
        }
        BRIDGE.disconnect(&key).await;
    }
    let config = server(&row, endpoint(state, &row).await?);
    let open = BRIDGE
        .connect_until(config.clone(), stop)
        .await
        .map_err(|e| Trouble::server(&row, &config, &e))?;
    BRIDGE.breaker().reset(&key);
    tokio::spawn(watch(db.clone(), id.to_owned(), Arc::clone(&open)));
    Ok((row, open))
}

/// Whether `open` was opened with what `row` says.
fn is_current(open: &Connection, row: &Row) -> bool {
    open.server().get("revision") == Some(&json!(row.revision))
}

/// Closes `open` once its row no longer allows it.
async fn watch(db: PgPool, id: String, open: Arc<Connection>) {
    let current = |open: &Arc<Connection>| {
        BRIDGE
            .connection(&bridge_id(&id))
            .is_some_and(|c| Arc::ptr_eq(&c, open))
    };
    while current(&open) {
        tokio::time::sleep(WATCH).await;
        match row(&db, &id).await {
            Ok(Some(row)) if row.active() && is_current(&open, &row) => {}
            Ok(_) => {
                let gate = gate(&id);
                let _one = gate.one.lock().await;
                if current(&open) {
                    BRIDGE.disconnect(&bridge_id(&id)).await;
                }
                return;
            }
            // Every use reads the row itself; closing can wait.
            Err(err) => tracing::warn!(%err, "Checking a space connection failed"),
        }
    }
}

/// Closes the connection `id` and ends what waits for it; its program has ended
/// on return.
pub(crate) async fn close(id: &str) {
    let id = id.to_owned();
    let closed = tokio::spawn(async move {
        let gate = gate(&id);
        gate.end_uses();
        let _one = gate.one.lock().await;
        BRIDGE.disconnect(&bridge_id(&id)).await;
    });
    if let Err(err) = closed.await {
        tracing::error!(%err, "Closing a space connection failed");
    }
}

/// Closes every connection (shutdown).
pub(crate) async fn stop() {
    BRIDGE.disconnect_all().await;
}

/// What a server says about a tool, as far as an owner sees and releases it.
const SHOWN: [&str; 6] = [
    "name",
    "title",
    "description",
    "inputSchema",
    "outputSchema",
    "annotations",
];

/// One tool as the server describes it now.
pub(crate) struct Offered {
    pub(crate) name: String,
    /// What an owner releases: all of [`SHOWN`] that the server gives.
    pub(crate) definition: Value,
    pub(crate) hash: String,
}

impl Offered {
    fn new(tool: &Value) -> Option<Self> {
        let name = tool.get("name")?.as_str()?.to_owned();
        let definition: Map<String, Value> = SHOWN
            .into_iter()
            .filter_map(|k| Some((k.to_owned(), tool.get(k)?.clone())))
            .collect();
        Some(Self {
            name,
            hash: octipus_tools::recovery::argument_hash(&definition),
            definition: Value::Object(definition),
        })
    }
}

/// What the server of the connection `id` offers now.
pub(crate) async fn offered(state: &Arc<AppState>, id: &str) -> Result<Vec<Offered>, Trouble> {
    let stop = gate(id).stop();
    let _ends = stop.clone().drop_guard();
    let (_, tools) = unless_closed(&stop, listed(state, id, &stop)).await?;
    Ok(tools)
}

/// The connection `id` and what its server offers, asked anew: not every server
/// announces a changed list. Within [`READY`], however many pages it sends.
async fn listed(
    state: &Arc<AppState>,
    id: &str,
    stop: &CancellationToken,
) -> Result<(Arc<Connection>, Vec<Offered>), Trouble> {
    let list = async {
        let (mut row, mut open) = connect(state, id, stop).await?;
        if let Err(err) = open.reload_tools().await {
            // An idle session may have ended without a sign. Listing changes
            // nothing, so it is asked once more over a new connection.
            if open.catalog().status == Status::Connected {
                return Err(Trouble::server(&row, &open.server(), &err));
            }
            (row, open) = connect(state, id, stop).await?;
            open.reload_tools()
                .await
                .map_err(|e| Trouble::server(&row, &open.server(), &e))?;
        }
        let tools = open.catalog().tools;
        Ok((open, tools.iter().filter_map(Offered::new).collect()))
    };
    tokio::time::timeout(READY, list)
        .await
        .map_err(|_| Trouble::new("The connection was not ready in time."))?
}

/// What an owner released a tool for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Agents call it.
    Read,
    /// Agents propose calls, which run once an owner or editor has approved
    /// them ([`crate::connection_changes`]).
    Propose,
}

/// The release of one tool.
#[derive(Clone, sqlx::FromRow)]
pub(crate) struct Release {
    pub(crate) name: String,
    /// `read` or `propose`.
    pub(crate) mode: String,
    pub(crate) hash: String,
    /// [`Offered::definition`] as JSON.
    pub(crate) definition: String,
    /// For `propose`: the tool that reads the entry a call is about, and its
    /// arguments, each with the name of the argument that has its value.
    pub(crate) check_tool: Option<String>,
    pub(crate) check_arguments: Option<String>,
}

impl Release {
    pub(crate) fn is(&self, mode: Mode) -> bool {
        self.mode
            == if mode == Mode::Read {
                "read"
            } else {
                "propose"
            }
    }
}

/// What is released of the connection `id`, by name.
pub(crate) async fn releases<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: &str,
) -> Result<Vec<Release>, sqlx::Error> {
    sqlx::query_as(
        "SELECT name, mode, hash, definition::text, check_tool, check_arguments::text
           FROM space_connection_tools WHERE connection_id = $1::uuid ORDER BY name",
    )
    .bind(id)
    .fetch_all(db)
    .await
}

async fn released(db: &PgPool, id: &str, tool: &str, mode: Mode) -> Result<Release, Trouble> {
    let found = releases(db, id)
        .await
        .map_err(|e| Trouble::internal("read the release", &e))?;
    found
        .into_iter()
        .find(|r| r.name == tool && r.is(mode))
        .ok_or_else(|| {
            let what = if mode == Mode::Read { "reading" } else { "proposing changes" };
            Trouble::new(format!(
                "The tool \"{tool}\" is not released for {what}. An owner of this space can release it in the space's settings."
            ))
        })
}

/// A connection whose server has just listed its tools.
struct Ready {
    db: PgPool,
    id: String,
    row: Row,
    open: Arc<Connection>,
    tools: Vec<Offered>,
}

impl Ready {
    /// Opens the connection `id` for a call of `tool`.
    async fn new(
        state: &Arc<AppState>,
        id: &str,
        tool: &str,
        mode: Mode,
        stop: &CancellationToken,
    ) -> Result<Self, Trouble> {
        let failed = |err: &dyn std::fmt::Display| Trouble::internal("read the connection", err);
        let db = state.db().map_err(|e| failed(&e))?;
        // Before connecting: a blocked tool starts nothing.
        released(db, id, tool, mode).await?;
        let (open, tools) = listed(state, id, stop).await?;
        // The server can take its time to list: what holds is what is stored now.
        let row = row(db, id)
            .await
            .map_err(|e| failed(&e))?
            .ok_or_else(Trouble::changed)?;
        if let Some(why) = row.unusable() {
            return Err(Trouble::new(why));
        }
        if !is_current(&open, &row) {
            return Err(Trouble::changed());
        }
        Ok(Self {
            db: db.clone(),
            id: id.to_owned(),
            row,
            open,
            tools,
        })
    }

    /// The hash of `tool`, if it is released for `mode` and the server still
    /// offers it so.
    async fn allowed(&self, tool: &str, mode: Mode) -> Result<String, Trouble> {
        let hash = released(&self.db, &self.id, tool, mode).await?.hash;
        match self.tools.iter().find(|t| t.name == tool) {
            Some(now) if now.hash == hash => Ok(hash),
            Some(_) => Err(Trouble::new(format!(
                "The tool \"{tool}\" is no longer the version that was released, so it is blocked. An owner of this space has to look at it again in the space's settings."
            ))),
            None => Err(Trouble::new(format!(
                "\"{}\" no longer offers the tool \"{tool}\".",
                self.row.name
            ))),
        }
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<Value, ToolError> {
        BRIDGE.call_tool_on(&self.open, tool, arguments).await
    }

    fn trouble(&self, err: &ToolError) -> Trouble {
        Trouble::server(&self.row, &self.open.server(), err.message())
    }
}

/// Calls a tool that an owner released for reading, if the server still offers
/// it as released and `fits` has no objection to the connection as it is then.
pub(crate) async fn read(
    state: &Arc<AppState>,
    id: &str,
    tool: &str,
    arguments: Value,
    fits: impl AsyncFnOnce(&Row) -> Result<(), String>,
) -> Result<Value, Trouble> {
    let stop = gate(id).stop();
    let _ends = stop.clone().drop_guard();
    unless_closed(&stop, async {
        let ready = Ready::new(state, id, tool, Mode::Read, &stop).await?;
        ready.allowed(tool, Mode::Read).await?;
        fits(&ready.row).await.map_err(Trouble::new)?;
        ready
            .call(tool, arguments)
            .await
            .map_err(|e| ready.trouble(&e))
    })
    .await
}

/// An approved call.
pub(crate) struct Order {
    pub(crate) tool: String,
    /// The hash it was released with when the call was proposed.
    pub(crate) hash: String,
    pub(crate) arguments: Value,
    /// The tool that reads its entry, its hash then, and its arguments.
    pub(crate) check: Option<(String, String, Value)>,
}

/// How an approved call ended.
pub(crate) enum Sent {
    /// The server answered; the answer can be an error of the tool.
    Answer(Value),
    /// The server refused the request without doing anything.
    Refused(String),
    /// Nothing was sent.
    Held(String),
    /// It was sent, and nobody knows whether it was done.
    Lost(String),
}

/// Sends an approved call once. `same` compares what the check has read, `go`
/// records that the call is sent: whichever refuses, nothing is sent.
pub(crate) async fn send(
    state: &Arc<AppState>,
    id: &str,
    order: Order,
    same: impl FnOnce(&Value) -> Result<(), String>,
    go: impl AsyncFnOnce() -> Result<(), String>,
) -> Sent {
    let Order {
        tool,
        hash,
        arguments,
        check,
    } = order;
    let changed = || {
        Trouble::new(
            "A tool of this change was released again with another description after it was proposed.",
        )
    };
    let stop = gate(id).stop();
    let _ends = stop.clone().drop_guard();
    let ready = unless_closed(&stop, async {
        let ready = Ready::new(state, id, &tool, Mode::Propose, &stop).await?;
        if let Some((check, check_hash, arguments)) = check {
            if ready.allowed(&check, Mode::Read).await? != check_hash {
                return Err(changed());
            }
            let entry = ready
                .call(&check, arguments)
                .await
                .map_err(|e| ready.trouble(&e))?;
            same(&entry).map_err(Trouble::new)?;
        }
        if ready.allowed(&tool, Mode::Propose).await? != hash {
            return Err(changed());
        }
        Ok(ready)
    })
    .await;
    let ready = match ready {
        Ok(ready) => ready,
        Err(trouble) => return Sent::Held(trouble.message),
    };
    if let Err(why) = go().await {
        return Sent::Held(why);
    }
    // From here on it counts as sent, also when the connection is closed.
    let sent = tokio::select! {
        biased;
        sent = ready.call(&tool, arguments) => sent,
        () = stop.cancelled() => return Sent::Lost(Trouble::changed().message),
    };
    match sent {
        Ok(answer) => Sent::Answer(answer),
        Err(err) => {
            let message = ready.trouble(&err).message;
            match err {
                ToolError::NotExecuted(_) => Sent::Held(message),
                ToolError::Failed(err) if is_refusal(&err) => Sent::Refused(message),
                ToolError::Failed(_) => Sent::Lost(message),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Row {
        Row {
            id: "1".into(),
            workspace_id: "2".into(),
            name: "Plants".into(),
            transport: "http".into(),
            protection_level: 1,
            call_timeout_seconds: 5,
            change_ttl_hours: 1,
            revision: 1,
            endpoint_revision: 1,
            state: "active".into(),
        }
    }

    #[test]
    fn a_member_reads_what_can_be_done() {
        let none = Map::new();
        let vault = json!({"token": "{{secret:board}}"});
        let refused =
            octipus_tools::middleware::credential_refusal("mcp", "get", vault.as_object().unwrap());
        let t = Trouble::server(&row(), &none, &refused.unwrap());
        assert!(t.message.contains("name a stored secret ({{secret:...}})"));
        let open = "MCP server circuit open: space:1 (cooldown 9ms remaining)";
        let t = Trouble::server(&row(), &none, open);
        assert!(t.message.contains("nobody can use it for about a minute"));
        assert!(!t.message.contains("space:1") && t.detail.is_none());
    }

    #[test]
    fn a_server_has_the_whole_minute_to_start() {
        let config = server(&row(), Map::new());
        assert_eq!(config["startTimeoutMs"], json!(READY.as_millis()));
    }

    #[test]
    fn trouble_names_the_kind_and_at_most_the_host() {
        let remote = json!({"sseUrl": "https://ann:pa55word@tracker.example/mcp?key=s3cret"});
        let program = json!({"command": "/opt/s3cret/run"});
        for (config, err, detail) in [
            (
                &remote,
                "MCP POST to https://tracker.example failed (401): Unauthorized",
                "tracker.example refused the login (HTTP 401).",
            ),
            (
                &remote,
                "MCP POST to https://tracker.example failed (500): s3cret",
                "tracker.example answered with HTTP 500.",
            ),
            (
                &remote,
                "s3cret",
                "There is no connection to tracker.example.",
            ),
            (
                &remote,
                "The MCP server sent more than 9 bytes in one message",
                "An answer was too large.",
            ),
            (
                &program,
                "spawn /opt/s3cret/run ENOENT",
                "The program was not found on the Octipus machine.",
            ),
            (
                &program,
                "s3cret",
                "The program could not be started, or it ended.",
            ),
        ] {
            let t = Trouble::server(&row(), config.as_object().unwrap(), err);
            assert_eq!(t.message, "\"Plants\" cannot be reached.");
            assert_eq!(t.detail.as_deref(), Some(detail));
        }
        let config = remote.as_object().unwrap();
        let t = Trouble::server(&row(), config, "MCP Error -32602: id is missing");
        assert!(t.message.ends_with("id is missing") && t.detail.is_none());
    }

    /// Whatever else works with MCP servers must not find these: only the
    /// settings and the tool that checks the release may come here.
    #[test]
    fn nothing_else_uses_the_connections_of_spaces() {
        let mut users = Vec::new();
        let mut open = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src"
        ))];
        while let Some(dir) = open.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    open.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && std::fs::read_to_string(&path)
                        .unwrap()
                        .contains("space_bridge::")
                {
                    users.push(path.file_name().unwrap().to_str().unwrap().to_owned());
                }
            }
        }
        users.sort();
        assert_eq!(
            users,
            [
                "filing.rs",
                "lib.rs", // the end of the process
                "mod.rs", // connection_changes
                "project_connections.rs",
                "runner.rs",
                "space_bridge.rs", // this test
                "space_changes.rs",
                "space_connections.rs",
                "space_connections_pg_tests.rs",
            ]
        );
    }

    #[test]
    fn a_release_covers_everything_an_owner_sees() {
        let tool = json!({"name": "a", "title": "t", "description": "b", "inputSchema": {"x": 1, "y": 2},
            "outputSchema": {"o": 1},
            "annotations": {"readOnlyHint": true}, "_meta": {"n": 1}});
        let hash = |t: &Value| Offered::new(t).unwrap().hash;
        for (key, value) in [
            ("name", json!("z")),
            ("title", json!("z")),
            ("outputSchema", json!({"o": 2})),
            ("description", json!("z")),
            ("inputSchema", json!({"x": 1})),
            ("annotations", json!({"readOnlyHint": false})),
        ] {
            let mut other = tool.clone();
            other[key] = value;
            assert_ne!(hash(&other), hash(&tool), "{key}");
        }
        // Neither the order of keys nor what is not shown counts.
        let mut same = tool.clone();
        same["inputSchema"] = json!({"y": 2, "x": 1});
        same["_meta"] = json!({"n": 2});
        assert_eq!(hash(&same), hash(&tool));
    }
}
