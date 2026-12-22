//! The `task_state` tool group (`src/tools/task-state/index.ts` over
//! `src/db/repositories/task-state-repository.ts`): a spawned specialist
//! reads what its peers in the same session produced.
//!
//! Deliberate fix over Node (docs/plans/octipus-known-issues.md #10): an id
//! or session that is not a uuid answers `Task not found.` / a plain message
//! instead of Drizzle's `Failed query: …` with the SQL.

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::permissions::{Level, Permission};
use crate::profiles::is_uuid;
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "task_state";

const PERMISSIONS: &[Permission] = &[Permission {
    action: "read",
    description: "Read task_state rows for the current session",
    default_level: Level::Allow,
    dangerous: false,
}];

const ISO: &str = r#"'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'"#;

/// One row as Drizzle hands it to the handler (timestamps as `Date` JSON).
fn row_sql() -> String {
    format!(
        "json_build_object('id', id, 'sessionId', session_id, 'userId', user_id,
            'ownerAgent', owner_agent, 'taskKind', task_kind, 'status', status,
            'inputs', inputs, 'outputs', outputs, 'error', error,
            'createdAt', to_char(created_at AT TIME ZONE 'UTC', {ISO}),
            'updatedAt', to_char(updated_at AT TIME ZONE 'UTC', {ISO}))::text"
    )
}

pub struct TaskState {
    db: PgPool,
    handlers: Vec<Handler>,
}

impl TaskState {
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self {
            db,
            handlers: vec![
                Handler {
                    name: "list_recent_session_tasks",
                    description: "Discover what sibling agents have produced in this session. Use this BEFORE re-doing work a peer already finished — task_kind=\"agent_output\" rows from role X mean role X already ran. Returns newest first; output is a preview only, call read_task_state for the full payload. Returns [] when no peers have completed (you may be the first specialist).",
                    parameters: parameter_schema(&[
                        (
                            "limit",
                            "number",
                            "Max rows to return (default 20, max 100)",
                            false,
                            Some(json!(20)),
                        ),
                        (
                            "status",
                            "string",
                            "Filter to a single status. Omit for all.",
                            false,
                            None,
                        ),
                        (
                            "owner_agent",
                            "string",
                            "Filter to one role id. Omit for all.",
                            false,
                            None,
                        ),
                    ]),
                    permission_action: "read",
                },
                Handler {
                    name: "read_task_state",
                    description: "Read the full inputs and outputs of a single task_state row. Use this after list_recent_session_tasks identifies a sibling result worth examining in depth.",
                    parameters: parameter_schema(&[(
                        "id",
                        "string",
                        "The task_state.id from list_recent_session_tasks",
                        true,
                        None,
                    )]),
                    permission_action: "read",
                },
            ],
        }
    }
}

fn failed(e: &sqlx::Error) -> ToolError {
    tracing::warn!(error = %e, "task_state: query failed");
    ToolError::Failed("Task state query failed.".into())
}

fn parse(row: &str) -> Result<Value, ToolError> {
    serde_json::from_str(row).map_err(|e| ToolError::Failed(e.to_string()))
}

/// `Math.min(Math.max((args.limit as number) || 20, 1), 100)`. `Ok(None)` is
/// `NaN`, which Drizzle drops (no `LIMIT`); `Err` a fraction, which
/// Postgres refuses as a `LIMIT` in Node.
#[allow(clippy::cast_possible_truncation)] // clamped to 1..=100 and integral
fn limit(v: Option<&Value>) -> Result<Option<i64>, ()> {
    let n = if truthy(v) {
        match v {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => octipus_models::js::string_to_number(s),
            Some(Value::Bool(b)) => Some(f64::from(u8::from(*b))),
            // ponytail: arrays/objects coerce oddly in JS (`[5]` is 5); no caller sends them.
            _ => None,
        }
    } else {
        Some(20.0)
    };
    let Some(n) = n.filter(|n| !n.is_nan()) else {
        return Ok(None);
    };
    let n = n.clamp(1.0, 100.0);
    if n.fract() == 0.0 {
        Ok(Some(n as i64))
    } else {
        Err(())
    }
}

/// `text.length > 240 ? text.slice(0, 240) + '…' : text`.
fn preview(outputs: &Value) -> String {
    let text = match outputs.get("text") {
        Some(Value::String(s)) => s.clone(),
        _ => octipus_models::js::stringify(outputs),
    };
    if octipus_models::js::utf16_len(&text) > 240 {
        format!(
            "{}…",
            &text[..octipus_models::js::utf16_to_byte(&text, 240)]
        )
    } else {
        text
    }
}

impl TaskState {
    async fn list(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
        let Ok(limit) = limit(args.get("limit")) else {
            return Err(ToolError::Failed("Task state query failed.".into()));
        };
        if !is_uuid(&ctx.session_id) || (ctx.own_turns_only && !is_uuid(&ctx.user_id)) {
            return Err(ToolError::Failed("Task state query failed.".into()));
        }
        let user = ctx.own_turns_only.then_some(ctx.user_id.as_str());
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM task_state
             WHERE session_id = $1::uuid AND ($2::uuid IS NULL OR user_id = $2::uuid)
             ORDER BY created_at DESC LIMIT $3::bigint",
            row_sql()
        )))
        .bind(&ctx.session_id)
        .bind(user)
        .bind(limit)
        .fetch_all(&self.db)
        .await
        .map_err(|e| failed(&e))?;
        let status = args.get("status").filter(|v| truthy(Some(v)));
        let owner = args.get("owner_agent").filter(|v| truthy(Some(v)));
        let mut tasks = Vec::new();
        for row in &rows {
            let r = parse(row)?;
            if status.is_some_and(|s| r["status"] != *s)
                || owner.is_some_and(|o| r["ownerAgent"] != *o)
            {
                continue;
            }
            tasks.push(json!({
                "id": r["id"], "owner_agent": r["ownerAgent"], "task_kind": r["taskKind"],
                "status": r["status"], "updated_at": r["updatedAt"],
                "output_preview": preview(&r["outputs"]),
            }));
        }
        Ok(json!({ "count": tasks.len(), "tasks": tasks }))
    }

    async fn read(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
        let not_found = json!({ "error": "Task not found." });
        let id = match args.get("id") {
            Some(Value::String(s)) if is_uuid(s) => s,
            _ => return Ok(not_found),
        };
        let row: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM task_state WHERE id = $1::uuid LIMIT 1",
            row_sql()
        )))
        .bind(id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| failed(&e))?;
        let Some(r) = row.as_deref().map(parse).transpose()? else {
            return Ok(not_found);
        };
        // Session isolation; a guest's turn reads its own turns' rows only.
        if r["sessionId"].as_str() != Some(ctx.session_id.as_str())
            || (ctx.own_turns_only && r["userId"].as_str() != Some(ctx.user_id.as_str()))
        {
            return Ok(json!({ "error": "Task is not in the current session." }));
        }
        Ok(json!({
            "id": r["id"], "owner_agent": r["ownerAgent"], "task_kind": r["taskKind"],
            "status": r["status"], "inputs": r["inputs"], "outputs": r["outputs"], "error": r["error"],
            "created_at": r["createdAt"], "updated_at": r["updatedAt"],
        }))
    }
}

impl ToolGroup for TaskState {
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
        let rt =
            tokio::runtime::Handle::try_current().map_err(|e| ToolError::Failed(e.to_string()))?;
        match name {
            "list_recent_session_tasks" => rt.block_on(self.list(args, ctx)),
            "read_task_state" => rt.block_on(self.read(args, ctx)),
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_is_js_clamped() {
        assert_eq!(limit(None), Ok(Some(20)));
        assert_eq!(limit(Some(&json!(0))), Ok(Some(20)));
        assert_eq!(limit(Some(&json!(500))), Ok(Some(100)));
        assert_eq!(limit(Some(&json!(-3))), Ok(Some(1)));
        assert_eq!(limit(Some(&json!("7"))), Ok(Some(7)));
        assert_eq!(limit(Some(&json!(true))), Ok(Some(1)));
        assert_eq!(limit(Some(&json!("x"))), Ok(None));
        assert_eq!(limit(Some(&json!(2.5))), Err(()));
    }

    #[test]
    fn preview_cuts_at_240_utf16_units() {
        let long = "é".repeat(300);
        let p = preview(&json!({ "text": long }));
        assert_eq!(p.chars().count(), 241);
        assert!(p.ends_with('…'));
        assert_eq!(preview(&json!({ "b": 1, "2": 2 })), r#"{"2":2,"b":1}"#);
    }

    #[test]
    fn limit_distinguishes_falsy_numbers_from_truthy_strings() {
        for v in [Value::Null, json!(false), json!(""), json!(-0.0)] {
            assert_eq!(limit(Some(&v)), Ok(Some(20)), "{v}");
        }
        for v in [json!("0"), json!(" "), json!(0.5), json!("-Infinity")] {
            assert_eq!(limit(Some(&v)), Ok(Some(1)), "{v}");
        }
        assert_eq!(limit(Some(&json!("Infinity"))), Ok(Some(100)));
        assert_eq!(limit(Some(&json!("1.5"))), Err(()));
        assert_eq!(limit(Some(&json!("NaN"))), Ok(None));
    }

    #[test]
    fn preview_exact_boundary_and_empty_text_are_preserved() {
        for n in [0, 239, 240] {
            let text = "x".repeat(n);
            assert_eq!(preview(&json!({ "text": text })), text);
        }
        assert_eq!(
            preview(&json!({ "text": "x".repeat(241) })),
            format!("{}…", "x".repeat(240))
        );
        assert_eq!(
            preview(&json!({ "text": "😀".repeat(120) })),
            "😀".repeat(120)
        );
        assert_eq!(
            preview(&json!({ "text": "😀".repeat(121) })),
            format!("{}…", "😀".repeat(120))
        );
        assert_eq!(preview(&json!({ "text": null })), r#"{"text":null}"#);
    }
}
