//! The MCP servers of shared spaces: their rows, and one live connection to
//! each. They have a [`Bridge`] of their own, so nothing that works with the
//! servers of the install (`mcp_call_tool`, `/api/mcp`, code mode, plugins,
//! app pages, monitors) can see or reach one. Only the settings routes
//! ([`crate::routes::space_connections`]) and the agent's tools
//! ([`crate::tool_hosts::project_connections`]) use this module.
//!
//! A connection is opened when it is first needed and only while it is usable
//! ([`Row::state`]). The row is read again for every use, so a pause, a new
//! address or a lost right counts at once; [`watch`] closes what nobody uses.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use octipus_security::vault::{VaultCiphertext, VaultKeyRow};
use octipus_tools::mcp_client::{Bridge, Connection, Status, circuit_breaker};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::AppState;

static BRIDGE: LazyLock<Arc<Bridge>> = LazyLock::new(|| Arc::new(Bridge::default()));

/// One open or close per connection at a time.
static GATES: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

/// How often an open connection is checked against its row.
const WATCH: Duration = Duration::from_secs(30);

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
    revision: i32,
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
/// `detail` can name the address and is for whoever may set it.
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

    /// What the bridge reported. Only the server's own answer and a timeout
    /// are free of the address.
    fn server(row: &Row, err: String) -> Self {
        let name = &row.name;
        if err.starts_with("MCP Error ") {
            return Self::new(format!("\"{name}\" answered: {err}"));
        }
        if err.starts_with("MCP request timeout") {
            return Self::new(format!("\"{name}\" did not answer in time."));
        }
        Self {
            message: format!("\"{name}\" cannot be reached."),
            detail: Some(err),
        }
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

pub(crate) async fn row(db: &PgPool, id: &str) -> Result<Option<Row>, sqlx::Error> {
    Ok(select(db, "c.id = $1::uuid", id).await?.pop())
}

async fn select(db: &PgPool, filter: &str, key: &str) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT c.id::text, c.workspace_id::text, c.name, c.transport, c.protection_level,
                c.call_timeout_seconds, c.revision, {STATE} AS state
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
        ("revision", json!(row.revision)),
        // The program does not get this server's environment, and what it logs
        // is no answer.
        ("isolatedEnv", json!(true)),
        ("stderrAsError", json!(false)),
    ] {
        server.insert(key.to_owned(), value);
    }
    server
}

fn bridge_id(id: &str) -> String {
    format!("space:{id}")
}

fn gate(id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut gates = GATES.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(gates.entry(id.to_owned()).or_default())
}

/// The connection `id` as its row says now, opened if it is not open. In a
/// task of its own: a caller that goes away must not leave a program half
/// started.
async fn connect(state: &Arc<AppState>, id: &str) -> Result<(Row, Arc<Connection>), Trouble> {
    let (state, id) = (Arc::clone(state), id.to_owned());
    tokio::spawn(async move { connect_now(&state, &id).await })
        .await
        .map_err(|e| Trouble::internal("open the connection", &e))?
}

async fn connect_now(state: &AppState, id: &str) -> Result<(Row, Arc<Connection>), Trouble> {
    let gate = gate(id);
    let _one = gate.lock().await;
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
        if open.catalog().status == Status::Connected
            && open.server().get("revision") == Some(&json!(row.revision))
        {
            return Ok((row, open));
        }
        BRIDGE.disconnect(&key).await;
    }
    let config = server(&row, endpoint(state, &row).await?);
    let open = BRIDGE
        .connect(config)
        .await
        .map_err(|e| Trouble::server(&row, e))?;
    circuit_breaker().reset(&key);
    tokio::spawn(watch(db.clone(), id.to_owned(), Arc::clone(&open)));
    Ok((row, open))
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
            Ok(Some(row)) if row.active() => {}
            Ok(_) => {
                let gate = gate(&id);
                let _one = gate.lock().await;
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

/// Closes the connection `id`; its program has ended on return.
pub(crate) async fn close(id: &str) {
    let id = id.to_owned();
    let closed = tokio::spawn(async move {
        let gate = gate(&id);
        let _one = gate.lock().await;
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

/// One tool as the server describes it now.
pub(crate) struct Offered {
    pub(crate) name: String,
    /// What an owner releases: name, description, input schema, annotations.
    pub(crate) definition: Value,
    pub(crate) hash: String,
}

impl Offered {
    fn new(tool: &Value) -> Option<Self> {
        let name = tool.get("name")?.as_str()?.to_owned();
        let definition: Map<String, Value> = ["name", "description", "inputSchema", "annotations"]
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

/// The connection and what its server offers now, asked anew: not every server
/// announces a changed list.
pub(crate) async fn offered(
    state: &Arc<AppState>,
    id: &str,
) -> Result<(Row, Vec<Offered>), Trouble> {
    let (mut row, mut open) = connect(state, id).await?;
    if let Err(err) = open.reload_tools().await {
        // An idle session may have ended without a sign. Listing changes
        // nothing, so it is asked once more over a new connection.
        if open.catalog().status == Status::Connected {
            return Err(Trouble::server(&row, err));
        }
        (row, open) = connect(state, id).await?;
        open.reload_tools()
            .await
            .map_err(|e| Trouble::server(&row, e))?;
    }
    let tools = open
        .catalog()
        .tools
        .iter()
        .filter_map(Offered::new)
        .collect();
    Ok((row, tools))
}

/// The hash an owner released `tool` with.
async fn released(db: &PgPool, id: &str, tool: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT hash FROM space_connection_tools WHERE connection_id = $1::uuid AND name = $2",
    )
    .bind(id)
    .bind(tool)
    .fetch_optional(db)
    .await
}

/// Calls a tool that an owner released for reading, if the server still offers
/// it as released.
pub(crate) async fn read(
    state: &Arc<AppState>,
    id: &str,
    tool: &str,
    arguments: Value,
) -> Result<(Row, Value), Trouble> {
    let blocked = || {
        Trouble::new(format!(
            "The tool \"{tool}\" is not released for reading. An owner of this space can release it in the space's settings."
        ))
    };
    let db = state
        .db()
        .map_err(|e| Trouble::internal("read the release", &e))?;
    // Before connecting: a blocked tool starts nothing.
    let hash = released(db, id, tool)
        .await
        .map_err(|e| Trouble::internal("read the release", &e))?
        .ok_or_else(blocked)?;
    let (row, tools) = offered(state, id).await?;
    match tools.iter().find(|t| t.name == tool) {
        Some(now) if now.hash == hash => {}
        Some(_) => {
            return Err(Trouble::new(format!(
                "The tool \"{tool}\" was changed by its server after it was released, so it is blocked. An owner of this space has to look at it again in the space's settings."
            )));
        }
        None => {
            return Err(Trouble::new(format!(
                "\"{}\" no longer offers the tool \"{tool}\".",
                row.name
            )));
        }
    }
    match BRIDGE.call_tool(&bridge_id(id), tool, arguments).await {
        Ok(result) => Ok((row, result)),
        Err(err) => Err(Trouble::server(&row, err)),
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
            revision: 1,
            state: "active".into(),
        }
    }

    #[test]
    fn only_the_detail_names_the_address() {
        let err = "MCP POST to http://10.0.0.5/mcp?key=s3cret failed (401): no";
        let t = Trouble::server(&row(), err.into());
        assert_eq!(t.message, "\"Plants\" cannot be reached.");
        assert_eq!(t.detail.as_deref(), Some(err));
        let t = Trouble::server(&row(), "MCP Error -32602: id is missing".into());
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
                "lib.rs", // the end of the process
                "project_connections.rs",
                "space_bridge.rs", // this test
                "space_connections.rs",
                "space_connections_pg_tests.rs",
            ]
        );
    }

    #[test]
    fn a_release_covers_everything_an_owner_sees() {
        let tool = json!({"name": "a", "description": "b", "inputSchema": {"x": 1, "y": 2},
            "annotations": {"readOnlyHint": true}, "_meta": {"n": 1}});
        let hash = |t: &Value| Offered::new(t).unwrap().hash;
        for (key, value) in [
            ("name", json!("z")),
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
