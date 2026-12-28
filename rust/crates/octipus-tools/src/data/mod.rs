//! The `data` tool group (`src/tools/data/index.ts`): read-only SQL against
//! a database the user registered in the vault (`sql_query`), and SQL over a
//! CSV / spreadsheet in the workspace (`csv_query`).
//!
//! The vault stays behind [`DataHost`] (`octipus-api` implements it on the
//! vault tables). `csv_query` runs its SQL on an isolated scratch Postgres
//! (`scratch_dsn`); Node uses a throwaway `PGlite` per call. Without one, the
//! schema mode still answers and a query answers [`NO_SCRATCH`].

pub mod query;
pub mod sheets;
pub mod sql_guard;
pub mod tabular;

use std::future::Future;

use serde_json::{Map, Value, json};

use crate::credential_redaction::{database_credential_values, redact_credential_data};
use crate::git::js_string;
use crate::permissions::{Level, Permission};
use crate::workspace_fs::{WorkspaceConfig, WorkspaceFs};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};

const ID: &str = "data";

/// The vault tag that makes an entry a database connection (the
/// authorisation boundary of `sql_query`).
pub const CONNECTION_TAG: &str = "database";

/// Ceiling on the serialized result (UTF-16 units of `JSON.stringify`).
const MAX_RESULT_CHARS: usize = 200_000;

/// The answer to a `csv_query` query on a server without a scratch database.
pub const NO_SCRATCH: &str =
    "csv_query needs the embedded scratch database, which this server has not configured";

/// `ConnectionEntry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub name: String,
    pub description: Option<String>,
    pub scope: String,
}

/// What the group reads from the vault.
pub trait DataHost: Send + Sync + 'static {
    /// `listConnections(userId, workspaceId)`: active entries tagged
    /// [`CONNECTION_TAG`] of the user (and the workspace) then `system`,
    /// first of each name, sorted by `localeCompare`.
    fn connections(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
    ) -> impl Future<Output = Result<Vec<Connection>, String>> + Send;
    /// `vault.getForAgent({ userId, toolId: 'data', agentId }, name)`.
    fn get_for_agent(
        &self,
        user_id: &str,
        agent_id: &str,
        name: &str,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;
}

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "query",
        description: "Run read-only SQL against a registered database connection",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "read",
        description: "Read and query CSV / spreadsheet files in the workspace",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "list",
        description: "List the database connections registered for this user",
        default_level: Level::Allow,
        dangerous: false,
    },
];

fn handlers() -> Vec<Handler> {
    let mut sql = parameter_schema(&[
        (
            "connection",
            "string",
            "Connection name from list_connections",
            true,
            None,
        ),
        ("query", "string", "One read-only SQL statement", true, None),
        (
            "params",
            "array",
            "Values for the $1, $2 placeholders in the query",
            false,
            None,
        ),
        (
            "limit",
            "number",
            "Maximum rows to return (default 200, max 5000)",
            false,
            Some(json!(200)),
        ),
        (
            "timeout_ms",
            "number",
            "Server-side statement timeout in milliseconds (default 30000, max 120000)",
            false,
            Some(json!(30000)),
        ),
    ]);
    sql["properties"]["params"]["items"] = json!({ "type": "string" });
    vec![
        Handler {
            name: "list_connections",
            description: "List the database connections this user has registered. A connection is a vault secret holding a PostgreSQL connection string, tagged \"database\". Call this before sql_query rather than guessing a name.",
            parameters: parameter_schema(&[]),
            permission_action: "list",
        },
        Handler {
            name: "sql_query",
            description: "Run ONE read-only SQL statement against a registered database and return the rows. Reads only: the statement must be a SELECT, WITH, EXPLAIN, SHOW, TABLE or VALUES, and it runs inside a read-only transaction, so INSERT / UPDATE / DDL will be refused. Pass the connection NAME from list_connections, never a connection string. Use $1, $2 placeholders and `params` rather than pasting values into the SQL.",
            parameters: sql,
            permission_action: "query",
        },
        Handler {
            name: "csv_query",
            description: "Run read-only SQL over a CSV, TSV or spreadsheet file in the workspace. The rows are loaded into a temporary table (named `data` unless you set `table`) and the statement runs against it in PostgreSQL SQL. Call it WITHOUT a query first to see the column names and inferred types, then again with the query.",
            parameters: parameter_schema(&[
                (
                    "path",
                    "string",
                    "Path to the file, relative to the workspace",
                    true,
                    None,
                ),
                (
                    "query",
                    "string",
                    "One read-only SQL statement over the table. Omit to inspect the schema instead.",
                    false,
                    None,
                ),
                (
                    "table",
                    "string",
                    "Name the loaded table (default \"data\")",
                    false,
                    Some(json!("data")),
                ),
                (
                    "sheet",
                    "string",
                    "Worksheet name, for a multi-sheet spreadsheet",
                    false,
                    None,
                ),
                (
                    "limit",
                    "number",
                    "Maximum rows to return (default 200, max 5000)",
                    false,
                    Some(json!(200)),
                ),
            ]),
            permission_action: "read",
        },
    ]
}

/// The `data` group.
pub struct Data<H> {
    host: H,
    workspace: WorkspaceConfig,
    scratch_dsn: Option<String>,
    handlers: Vec<Handler>,
}

impl<H: DataHost> Data<H> {
    /// `scratch_dsn`: an isolated Postgres server `csv_query` may create
    /// temporary tables on (never the application database: a query could
    /// read every table there).
    #[must_use]
    pub fn new(host: H, workspace: WorkspaceConfig, scratch_dsn: Option<String>) -> Self {
        Self {
            host,
            workspace,
            scratch_dsn,
            handlers: handlers(),
        }
    }

    async fn exec(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        match name {
            "list_connections" => {
                let user = require_user(ctx)?;
                let connections = self
                    .host
                    .connections(user, ctx.workspace_id.as_deref())
                    .await
                    .map_err(ToolError::Failed)?;
                if connections.is_empty() {
                    return Ok(json!({
                        "connections": [],
                        "hint": format!("No database connections are registered. The user can add one by storing a postgres:// URL in the vault with the tag \"{CONNECTION_TAG}\"."),
                    }));
                }
                Ok(json!({ "connections": connections.iter().map(entry).collect::<Vec<_>>() }))
            }
            "sql_query" => self.sql_query(args, ctx).await,
            "csv_query" => self.csv_query(args, ctx).await,
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }

    async fn sql_query(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let user = require_user(ctx)?;
        let name = js_string_or_empty(args.get("connection"));
        let name = octipus_models::js::trim(&name).to_owned();

        let connections = self
            .host
            .connections(user, ctx.workspace_id.as_deref())
            .await
            .map_err(ToolError::Failed)?;
        if !connections.iter().any(|c| c.name == name) {
            let error = if connections.is_empty() {
                format!(
                    "No database connections are registered. Store a postgres:// URL in the vault tagged \"{CONNECTION_TAG}\" first."
                )
            } else {
                let names: Vec<&str> = connections.iter().map(|c| c.name.as_str()).collect();
                format!(
                    "Unknown connection \"{name}\". Available: {}",
                    names.join(", ")
                )
            };
            return Ok(json!({ "error": error }));
        }

        let Some(dsn) = self
            .host
            .get_for_agent(user, &ctx.agent_id, &name)
            .await
            .map_err(ToolError::Failed)?
        else {
            // Listed but unreadable: the entry's own allowlist excludes this
            // tool or agent.
            return Ok(
                json!({ "error": format!("Connection \"{name}\" is not readable by this tool. Check the secret's allowed tools.") }),
            );
        };

        let credentials = database_credential_values(&dsn);
        let params = args
            .get("params")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let outcome = query::run_postgres_query(
            &dsn,
            &js_string_or_empty(args.get("query")),
            &params,
            number_arg(args, "limit"),
            number_arg(args, "timeout_ms"),
        )
        .await;
        Ok(match outcome {
            Ok(result) => {
                let mut out = Map::new();
                out.insert("connection".into(), Value::String(name));
                out.extend(cap_result(result.into_map()));
                redact_credential_data(&Value::Object(out), &credentials)
            }
            Err(e) => json!({ "error": redact_credential_data(&Value::String(e), &credentials) }),
        })
    }

    async fn csv_query(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let path = js_string_or_empty(args.get("path"));
        let outside = || {
            Ok(
                json!({ "error": format!("Path \"{path}\" is outside the allowed workspace directories") }),
            )
        };
        let Ok(fs) = WorkspaceFs::for_agent(&self.workspace, ctx) else {
            return outside();
        };
        fs.ensure_root()
            .map_err(|e| crate::filesystem::fs_error(&e, "mkdir", &fs.root, None))?;
        let Ok(resolved) = fs.resolve(&path) else {
            return outside();
        };
        if !tabular::is_tabular_file(&resolved) {
            return Ok(
                json!({ "error": format!("{path} is not a CSV, TSV or spreadsheet — csv_query reads .csv, .tsv, .txt, .xls, .xlsx and .xlsm") }),
            );
        }

        let loaded = table_name(args.get("table")).and_then(|t| {
            tabular::load_tabular_file(&resolved, args.get("sheet").and_then(Value::as_str), &t)
        });
        let table = match loaded {
            Ok(t) => t,
            Err(e) => return Ok(json!({ "error": e })),
        };

        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(|q| octipus_models::js::trim(q).to_owned())
            .unwrap_or_default();
        if query.is_empty() {
            // Schema mode: a model that has not seen the header cannot
            // write a correct query.
            let mut out = Map::new();
            out.insert("path".into(), json!(path));
            out.insert("table".into(), json!(table.name));
            out.insert("sheet".into(), json!(table.sheet));
            if let Some(sheets) = &table.sheets {
                out.insert("sheets".into(), json!(sheets));
            }
            out.insert("rows".into(), json!(table.total_rows));
            out.insert("truncated".into(), json!(table.truncated));
            out.insert("columns".into(), table.columns.iter().map(column).collect());
            let sample: Vec<Value> = table
                .rows
                .iter()
                .take(5)
                .map(|r| Value::Array(r.iter().map(sample_cell).collect()))
                .collect();
            out.insert("sample".into(), Value::Array(sample));
            out.insert(
                "hint".into(),
                json!(format!(
                    "Call csv_query again with a query, e.g. SELECT * FROM {} LIMIT 10",
                    table.name
                )),
            );
            return Ok(Value::Object(out));
        }

        let Some(scratch) = self.scratch_dsn.as_deref() else {
            return Ok(json!({ "error": NO_SCRATCH }));
        };
        let (name, total, truncated) = (table.name.clone(), table.total_rows, table.truncated);
        match query::run_tabular_query(scratch, &[table], &query, number_arg(args, "limit")).await {
            Ok(result) => {
                let mut out = Map::new();
                out.insert("path".into(), json!(path));
                out.insert("table".into(), json!(name));
                out.insert("sourceRows".into(), json!(total));
                out.insert("sourceTruncated".into(), json!(truncated));
                out.extend(cap_result(result.into_map()));
                Ok(Value::Object(out))
            }
            Err(e) => Ok(json!({ "error": e })),
        }
    }
}

impl<H: DataHost> ToolGroup for Data<H> {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.exec(name, args, ctx))
    }
}

/// `requireUser`: every query is per-user.
fn require_user(ctx: &ToolContext) -> Result<&str, ToolError> {
    if ctx.user_id.is_empty() {
        return Err(ToolError::Failed(
            "data tools require an authenticated user context".into(),
        ));
    }
    Ok(&ctx.user_id)
}

/// `String(v ?? '')`.
fn js_string_or_empty(v: Option<&Value>) -> String {
    v.filter(|v| !v.is_null())
        .map(js_string)
        .unwrap_or_default()
}

/// `typeof args[key] === 'number' ? args[key] : undefined`.
fn number_arg(args: &Map<String, Value>, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

/// `tableName`: a plain identifier, `data` by default.
fn table_name(raw: Option<&Value>) -> Result<String, String> {
    let name = raw
        .and_then(Value::as_str)
        .map(|s| octipus_models::js::trim(s).to_lowercase())
        .unwrap_or_default();
    if name.is_empty() {
        return Ok("data".into());
    }
    let mut chars = name.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name.len() <= 63
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok {
        return Err(format!(
            "Invalid table name \"{name}\" — use letters, digits and underscores, starting with a letter"
        ));
    }
    Ok(name)
}

fn entry(c: &Connection) -> Value {
    json!({ "name": c.name, "description": c.description, "scope": c.scope })
}

fn column(c: &tabular::TableColumn) -> Value {
    let mut m = Map::new();
    m.insert("name".into(), json!(c.name));
    m.insert("type".into(), json!(c.ty.as_str()));
    if let Some(o) = &c.original_name {
        m.insert("originalName".into(), json!(o));
    }
    Value::Object(m)
}

fn sample_cell(c: &tabular::Cell) -> Value {
    use tabular::Cell;
    match c {
        Cell::Null => Value::Null,
        Cell::Num(n) => octipus_models::js::number(*n),
        Cell::Bool(b) => Value::Bool(*b),
        Cell::Text(s) => Value::String(s.clone()),
        Cell::Date(ms) => tabular::iso(*ms).map_or(Value::Null, Value::String),
    }
}

/// `capResult`: halve the rows until `JSON.stringify(rows)` fits.
fn cap_result(mut m: Map<String, Value>) -> Map<String, Value> {
    let too_big = |rows: &Value| {
        octipus_models::js::utf16_len(&octipus_models::js::stringify(rows)) > MAX_RESULT_CHARS
    };
    while let Some(Value::Array(rows)) = m.get_mut("rows") {
        if rows.is_empty() || !too_big(&Value::Array(rows.clone())) {
            break;
        }
        rows.truncate(rows.len() / 2);
        m.insert("truncated".into(), Value::Bool(true));
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_names_and_caps() {
        assert_eq!(table_name(None).unwrap(), "data");
        assert_eq!(table_name(Some(&json!(" Sales_2 "))).unwrap(), "sales_2");
        assert_eq!(
            table_name(Some(&json!("1x"))).unwrap_err(),
            "Invalid table name \"1x\" — use letters, digits and underscores, starting with a letter"
        );
        let rows: Vec<Value> = (0..1000).map(|_| json!(["x".repeat(400)])).collect();
        let m = cap_result(
            json!({ "rows": rows, "truncated": false })
                .as_object()
                .cloned()
                .unwrap(),
        );
        assert_eq!(m["rows"].as_array().unwrap().len(), 250);
        assert_eq!(m["truncated"], json!(true));
    }
    #[test]
    fn table_name_identifier_boundaries() {
        for name in ["a".repeat(63), "_".into(), " Sales_2 ".into()] {
            assert!(table_name(Some(&json!(name))).is_ok(), "{name}");
        }
        for name in [
            "a".repeat(64),
            "a-b".into(),
            "a.b".into(),
            "é".into(),
            "a;select".into(),
        ] {
            assert!(table_name(Some(&json!(name))).is_err(), "{name}");
        }
        for value in [Value::Null, json!(42), json!("\u{feff} \t")] {
            assert_eq!(table_name(Some(&value)).unwrap(), "data");
        }
    }

    #[test]
    fn result_cap_counts_utf16_and_keeps_boundary() {
        // JSON framing [["..."]] costs six UTF-16 units.
        for (text, kept) in [
            ("x".repeat(MAX_RESULT_CHARS - 6), true),
            ("x".repeat(MAX_RESULT_CHARS - 5), false),
            ("😀".repeat((MAX_RESULT_CHARS - 6) / 2), true),
            ("😀".repeat((MAX_RESULT_CHARS - 6) / 2 + 1), false),
        ] {
            let input = json!({ "rows": [[text]], "rowCount": 1, "truncated": false });
            let result = cap_result(input.as_object().unwrap().clone());
            assert_eq!(result["rows"].as_array().unwrap().len(), usize::from(kept));
            assert_eq!(result["truncated"], json!(!kept));
            assert_eq!(result["rowCount"], 1);
        }
    }

    #[test]
    fn result_cap_benchmark_preserves_order() {
        let input = json!({
            "rows": (0..1000).map(|i| json!([i, "😀".repeat(400)])).collect::<Vec<_>>(),
            "rowCount": 1000, "truncated": false
        });
        let started = std::time::Instant::now();
        for _ in 0..10 {
            let result = cap_result(input.as_object().unwrap().clone());
            let rows = result["rows"].as_array().unwrap();
            assert!(!rows.is_empty());
            assert_eq!(rows, &input["rows"].as_array().unwrap()[..rows.len()]);
            assert!(
                octipus_models::js::utf16_len(&octipus_models::js::stringify(&result["rows"]))
                    <= MAX_RESULT_CHARS
            );
            assert_eq!(result["truncated"], true);
        }
        eprintln!(
            "cap_result benchmark: 10 x 1000 rows, {:?}",
            started.elapsed()
        );
    }
}
