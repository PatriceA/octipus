//! The `scheduling` tool group (`src/tools/scheduling/index.ts` over
//! `HookManager`'s CRUD in `src/hooks/manager.ts`): the agent's way to list,
//! create, update, delete and toggle the user's hooks.
//!
//! Node's `HookManager` reloads its in-process hook cache after each write.
//! Rust has no such cache: the cron loop reads hook rows every tick, and the
//! event fan-out that reads Node's cache stays with Node until the hook
//! manager goes native (consistency audit, plan item 20a34fbe).
//!
//! Deliberate fixes over Node (docs/plans/octipus-known-issues.md, #10): a
//! hook id that is not a uuid answers `Hook not found` and a database
//! failure answers `Hook query failed.`; Node throws Drizzle's
//! `Failed query: …` with the SQL and its parameters.

use chrono::{DateTime, Local, Utc};
use octipus_rag::workspace_rule;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::cron_date::next_cron;
use crate::permissions::{Level, Permission};
use crate::profiles::is_uuid;
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "scheduling";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List hooks and tasks",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Create, update, delete hooks",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "propose",
        description: "Offer a schedule in the chat; nothing runs until you accept it",
        default_level: Level::Allow,
        dangerous: false,
    },
];

/// Most proposals a user can have open at once.
const MAX_PROPOSALS: i64 = 10;

/// A hook row as Drizzle hands it to the handler (timestamps as `Date` JSON).
const ROW: &str = r#"json_build_object(
    'id', id, 'userId', user_id, 'name', name, 'description', description,
    'trigger', trigger, 'triggerConfig', trigger_config, 'action', action,
    'actionConfig', action_config, 'isEnabled', is_enabled, 'executionCount', execution_count,
    'lastExecutedAt', to_char(last_executed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'nextRunAt', to_char(next_run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'lastError', last_error)::text"#;

/// `SERVER_TRIGGER_CONFIG_KEYS` (src/db/schema/hooks.ts): kept from the
/// stored row on an update, never taken from the caller.
const SERVER_KEYS: &str = "'heartbeatDayKey', 'heartbeatRunsToday', 'heartbeatSeen', \
    'heartbeatPermissionNotified', 'heartbeatInFlightUntil', 'heartbeatInFlightToken', 'watchState', 'runState'";

/// The `scheduling` group on a database pool. Handlers run on the blocking
/// pool (see `middleware::run_handler`) and block on the runtime there.
pub struct Scheduling {
    db: PgPool,
    handlers: Vec<Handler>,
}

impl Scheduling {
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self {
            db,
            handlers: handlers(),
        }
    }
}

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers() -> Vec<Handler> {
    let h = |name,
             description,
             permission_action,
             params: &[(&str, &str, &str, bool, Option<Value>)]| Handler {
        name,
        description,
        parameters: parameter_schema(params),
        permission_action,
    };
    vec![
        h(
            "list_hooks",
            "List all hooks/scheduled tasks for the current user. Returns name, trigger, schedule, status, last run.",
            "read",
            &[],
        ),
        h(
            "create_hook",
            "Create a new hook (scheduled task or event-triggered automation). For scheduled tasks, provide a cron expression. The hook notifies the user by default.",
            "write",
            &[
                ("name", "string", "Hook name", true, None),
                ("description", "string", "What this hook does", false, None),
                (
                    "trigger",
                    "string",
                    "Trigger type: schedule, webhook, message_received, agent_completed, agent_failed, tool_executed",
                    true,
                    None,
                ),
                (
                    "cron_expression",
                    "string",
                    "Cron expression for schedule triggers (e.g. \"*/30 * * * *\", \"0 9 * * *\", \"0 9 * * 1-5\")",
                    false,
                    None,
                ),
                (
                    "action",
                    "string",
                    "Action type: notify, spawn_agent, webhook, execute_tool",
                    true,
                    None,
                ),
                (
                    "notify_message",
                    "string",
                    "Message template for notify action. Use {{field.path}} for variables.",
                    false,
                    None,
                ),
                (
                    "agent_prompt",
                    "string",
                    "Prompt for spawn_agent action",
                    false,
                    None,
                ),
                (
                    "orchestrated",
                    "boolean",
                    "Route through rootAgent (for spawn_agent)",
                    false,
                    Some(json!(true)),
                ),
                (
                    "max_executions",
                    "number",
                    "Maximum number of times to execute (1 = one-time event, null = unlimited)",
                    false,
                    None,
                ),
                (
                    "is_enabled",
                    "boolean",
                    "Enable the hook immediately",
                    false,
                    Some(json!(true)),
                ),
            ],
        ),
        h(
            "propose_schedule",
            "Offer the user a schedule they did not ask for, when the conversation shows work that recurs or that they owe someone later. A card in the chat lets them accept, change the time or decline; nothing runs before that. Offer once, and not again after a no. When the user asks for a schedule or reminder, use create_hook.",
            "propose",
            &[
                ("name", "string", "Short name of the job", true, None),
                (
                    "kind",
                    "string",
                    "reminder (a message to the user) or agent (you do the task and report)",
                    true,
                    None,
                ),
                (
                    "text",
                    "string",
                    "The reminder's message, or the complete task for the agent, which will not see this conversation",
                    true,
                    None,
                ),
                (
                    "reason",
                    "string",
                    "One sentence for the user: what in the conversation this is for",
                    true,
                    None,
                ),
                (
                    "cron_expression",
                    "string",
                    "For recurring work, five fields (e.g. \"0 9 * * 1\")",
                    false,
                    None,
                ),
                (
                    "at",
                    "string",
                    "For one time: ISO 8601 with offset (e.g. \"2026-12-24T09:00:00+01:00\")",
                    false,
                    None,
                ),
            ],
        ),
        h(
            "update_hook",
            "Update an existing hook. Only provided fields are changed.",
            "write",
            &[
                ("id", "string", "Hook ID", true, None),
                ("name", "string", "New name", false, None),
                ("description", "string", "New description", false, None),
                (
                    "cron_expression",
                    "string",
                    "New cron expression (for schedule hooks)",
                    false,
                    None,
                ),
                ("is_enabled", "boolean", "Enable or disable", false, None),
                (
                    "notify_message",
                    "string",
                    "New message template (for notify action)",
                    false,
                    None,
                ),
                (
                    "agent_prompt",
                    "string",
                    "New agent prompt (for spawn_agent action)",
                    false,
                    None,
                ),
            ],
        ),
        h(
            "delete_hook",
            "Delete a hook by ID.",
            "write",
            &[("id", "string", "Hook ID to delete", true, None)],
        ),
        h(
            "toggle_hook",
            "Enable or disable a hook.",
            "write",
            &[
                ("id", "string", "Hook ID", true, None),
                (
                    "enabled",
                    "boolean",
                    "true to enable, false to disable",
                    true,
                    None,
                ),
            ],
        ),
    ]
}

fn db_failure(e: &sqlx::Error) -> ToolError {
    tracing::warn!(error = %e, "scheduling: query failed");
    ToolError::Failed("Hook query failed.".into())
}

fn parse(row: &str) -> Result<Value, ToolError> {
    serde_json::from_str(row).map_err(|e| ToolError::Failed(e.to_string()))
}

/// JavaScript's `String(v)` for a value a template literal interpolates.
// ponytail: objects/arrays stringify as JSON, not "[object Object]"; add when a caller sends them.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => octipus_models::js::stringify(other),
    }
}

/// A value as node-postgres sends it for a text/integer/boolean column:
/// bound as `JSON.stringify` text and read back with `#>> '{}'` (`null`
/// stays SQL NULL). JavaScript has no `3.0`: integral numbers are integers.
fn param(v: &Value) -> String {
    octipus_models::js::stringify(v)
}

/// `new Date(iso)` then `` `${date}` ``: JavaScript's `Date.prototype.toString`
/// on the server's local clock.
// ponytail: the zone name is ICU's; only UTC's is known here, other zones
// get the bare offset. Read the name from the zone database if a non-UTC
// server ever needs byte-equal messages.
fn date_to_string(iso: &str) -> String {
    let Ok(at) = DateTime::parse_from_rfc3339(iso) else {
        return "Invalid Date".into();
    };
    let local = at.with_timezone(&Local);
    let offset = local.offset().local_minus_utc();
    let name = if offset == 0 {
        " (Coordinated Universal Time)"
    } else {
        ""
    };
    format!("{}{name}", local.format("%a %b %d %Y %H:%M:%S GMT%z"))
}

/// `new Date(scheduledAt)` for the date-time strings a schedule stores, as
/// `toISOString`; `None` is an invalid date (Drizzle throws
/// `Invalid time value` writing it).
// ponytail: RFC 3339 only; JavaScript's Date parser also takes date-only and
// zone-less forms. Add them if a stored `scheduledAt` ever uses one.
fn js_date(v: &Value) -> Option<String> {
    let at = DateTime::parse_from_rfc3339(v.as_str()?).ok()?;
    Some(
        at.with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
    )
}

fn invalid_time() -> ToolError {
    ToolError::Failed("Invalid time value".into())
}

/// `getNextCronDate(String(expr))`, or Drizzle's error for an invalid date.
fn next_run(expr: &Value) -> Result<String, ToolError> {
    next_cron(&js_string(expr)).ok_or_else(invalid_time)
}

/// Call before switching a schedule on. A repeating one that was off past its
/// time waits for the next one; without this, the missed run fires at once. A
/// one-time job keeps its time.
///
/// # Errors
/// The database error.
pub async fn resume_schedule(db: &PgPool, id: &str) -> Result<(), sqlx::Error> {
    let cron: Option<Option<String>> = sqlx::query_scalar(
        "SELECT trigger_config->>'cronExpression' FROM hooks
          WHERE id = $1::uuid AND trigger = 'schedule' AND NOT is_enabled AND next_run_at <= now()",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    if let Some(next) = cron.flatten().and_then(|cron| next_cron(&cron)) {
        sqlx::query(
            "UPDATE hooks SET next_run_at = $2::timestamptz WHERE id = $1::uuid AND NOT is_enabled",
        )
        .bind(id)
        .bind(next)
        .execute(db)
        .await?;
    }
    Ok(())
}

fn get<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    args.get(key)
}

impl Scheduling {
    /// `getHook(id)`; an id that is not a uuid finds nothing (#10), and
    /// neither does a hook of another workspace or a shared space.
    async fn find(&self, id: &Value, ctx: &ToolContext) -> Result<Option<Value>, ToolError> {
        let Some(id) = id.as_str().filter(|id| is_uuid(id)) else {
            return Ok(None);
        };
        let row = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT {ROW} FROM hooks WHERE id = $1::uuid AND {} LIMIT 1",
            workspace_rule("hooks.workspace_id", "$2")
        )))
        .bind(id)
        .bind(&ctx.workspace_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        row.as_deref().map(parse).transpose()
    }

    /// `getHook` plus the owner check every by-id handler starts with.
    async fn owned(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Result<Value, Value>, ToolError> {
        let id = get(args, "id").unwrap_or(&Value::Null);
        Ok(match self.find(id, ctx).await? {
            None => Err(json!({ "error": "Hook not found" })),
            Some(h) if h["userId"].as_str() != Some(ctx.user_id.as_str()) => {
                Err(json!({ "error": "Not authorized" }))
            }
            Some(h) => Ok(h),
        })
    }

    async fn list_hooks(&self, ctx: &ToolContext) -> Result<Value, ToolError> {
        let rows = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT {ROW} FROM hooks WHERE user_id = $1::uuid AND {} ORDER BY priority DESC",
            workspace_rule("hooks.workspace_id", "$2")
        )))
        .bind(&ctx.user_id)
        .bind(&ctx.workspace_id)
        .fetch_all(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        if rows.is_empty() {
            return Ok(json!({ "hooks": [], "message": "No hooks configured." }));
        }
        let hooks = rows
            .iter()
            .map(|r| {
                let h = parse(r)?;
                Ok(json!({
                    "id": h["id"], "name": h["name"], "description": h["description"],
                    "trigger": h["trigger"], "triggerConfig": h["triggerConfig"],
                    "action": h["action"], "actionConfig": h["actionConfig"],
                    "isEnabled": h["isEnabled"], "executionCount": h["executionCount"],
                    "lastExecutedAt": h["lastExecutedAt"], "nextRunAt": h["nextRunAt"],
                    "lastError": h["lastError"],
                }))
            })
            .collect::<Result<Vec<_>, ToolError>>()?;
        Ok(json!({ "hooks": hooks }))
    }

    async fn create_hook(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let trigger = &args["trigger"];
        let action = &args["action"];

        let mut trigger_config = Map::new();
        if trigger == "schedule" && truthy(get(args, "cron_expression")) {
            trigger_config.insert("cronExpression".into(), args["cron_expression"].clone());
        }
        let mut action_config = Map::new();
        if action == "notify" {
            action_config.insert("notifyOwner".into(), json!(true));
            if truthy(get(args, "notify_message")) {
                action_config.insert("notifyMessage".into(), args["notify_message"].clone());
            }
        }
        if action == "spawn_agent" {
            if truthy(get(args, "agent_prompt")) {
                action_config.insert("agentPrompt".into(), args["agent_prompt"].clone());
            }
            let orchestrated = get(args, "orchestrated") != Some(&Value::Bool(false));
            action_config.insert("orchestrated".into(), json!(orchestrated));
            action_config.insert("notifyOwner".into(), json!(true));
        }

        // `HookManager.createHook`: a schedule's next run. The tool never
        // sets `scheduledAt`, so only the cron branch applies.
        let next_run_at = match trigger_config.get("cronExpression") {
            Some(expr) if trigger == "schedule" => Some(next_run(expr)?),
            _ => None,
        };
        let description = if truthy(get(args, "description")) {
            param(&args["description"])
        } else {
            "null".into()
        };
        let enabled = get(args, "is_enabled") != Some(&Value::Bool(false));
        // `...(max_executions != null ? { maxExecutions } : {})`: absent is the column default (NULL).
        let max = get(args, "max_executions").map_or_else(|| "null".into(), param);

        let row = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "INSERT INTO hooks (user_id, name, description, trigger, trigger_config, action, action_config,
                is_enabled, max_executions, next_run_at)
             VALUES ($1::uuid, $2::jsonb #>> '{{}}', $3::jsonb #>> '{{}}',
                ($4::jsonb #>> '{{}}')::trigger_type, $5::jsonb,
                ($6::jsonb #>> '{{}}')::action_type, $7::jsonb, $8,
                ($9::jsonb #>> '{{}}')::integer, $10::timestamptz)
             RETURNING {ROW}"
        )))
        .bind(&ctx.user_id)
        .bind(param(&args["name"]))
        .bind(description)
        .bind(param(trigger))
        .bind(param(&Value::Object(trigger_config)))
        .bind(param(action))
        .bind(param(&Value::Object(action_config)))
        .bind(enabled)
        .bind(max)
        .bind(next_run_at)
        .fetch_one(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        let hook = parse(&row)?;

        let next = match hook["nextRunAt"].as_str() {
            Some(at) => format!(" — next run: {}", date_to_string(at)),
            None => String::new(),
        };
        Ok(json!({
            "id": hook["id"], "name": hook["name"], "trigger": hook["trigger"],
            "action": hook["action"], "isEnabled": hook["isEnabled"], "nextRunAt": hook["nextRunAt"],
            "message": format!("Created hook \"{}\"{next}", js_string(&hook["name"])),
        }))
    }

    /// A schedule that is switched off and carries `triggerConfig.proposal`,
    /// which the conversation shows as a card. Accepting it is the user's own
    /// `PATCH /api/hooks/{id}`; there is no way to accept it from here.
    async fn propose_schedule(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let refuse = |why: &str| Ok(json!({ "error": why }));
        if !ctx.root || !is_uuid(&ctx.session_id) {
            return refuse("Only the agent the user is talking to can propose a schedule.");
        }
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
        };
        let (Some(name), Some(task), Some(reason)) = (text("name"), text("text"), text("reason"))
        else {
            return refuse("name, text and reason are needed.");
        };
        let (action, action_config) = match text("kind") {
            Some("reminder") => (
                "notify",
                json!({"notifyOwner": true, "notifyMessage": task}),
            ),
            Some("agent") => (
                "spawn_agent",
                json!({"agentPrompt": task, "orchestrated": true, "notifyOwner": true}),
            ),
            _ => return refuse("kind is reminder or agent."),
        };
        let proposal = json!({"sessionId": ctx.session_id, "reason": reason});
        let (config, next, max) = match (text("cron_expression"), text("at")) {
            (Some(cron), None) => {
                let Some(next) = next_cron(cron).filter(|_| cron.split_whitespace().count() == 5)
                else {
                    return refuse("cron_expression needs five valid fields.");
                };
                let config = json!({"cronExpression": cron, "proposal": proposal});
                (config, next, None)
            }
            (None, Some(at)) => {
                let Some(next) = js_date(&json!(at)) else {
                    return refuse("at needs a date and time with an offset.");
                };
                if DateTime::parse_from_rfc3339(&next).is_ok_and(|t| t <= Utc::now()) {
                    return refuse("at is in the past.");
                }
                let config = json!({"scheduledAt": next, "proposal": proposal});
                (config, next, Some(1_i32))
            }
            _ => return refuse("Give either cron_expression or at."),
        };
        let (here, all): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE trigger_config->'proposal'->>'sessionId' = $2), count(*)
             FROM hooks WHERE user_id = $1::uuid AND NOT is_enabled AND trigger_config ? 'proposal'",
        )
        .bind(&ctx.user_id)
        .bind(&ctx.session_id)
        .fetch_one(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        if here > 0 {
            return refuse("The user has not answered the last proposal in this conversation yet.");
        }
        if all >= MAX_PROPOSALS {
            return refuse("The user has too many unanswered proposals.");
        }
        sqlx::query(
            "INSERT INTO hooks (user_id, name, description, trigger, trigger_config, action,
                action_config, is_enabled, max_executions, next_run_at)
             VALUES ($1::uuid, $2, $3, 'schedule', $4::jsonb, $5::action_type, $6::jsonb, false, $7,
                $8::timestamptz)",
        )
        .bind(&ctx.user_id)
        .bind(name)
        .bind(reason)
        .bind(config.to_string())
        .bind(action)
        .bind(action_config.to_string())
        .bind(max)
        .bind(next)
        .execute(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        Ok(json!({
            "proposed": true,
            "message": "The user sees a card for this below the conversation. It is not scheduled; do not say that it is.",
        }))
    }

    #[allow(clippy::too_many_lines)] // one branch per Node field, in Node's order
    async fn update_hook(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let existing = match self.owned(args, ctx).await? {
            Ok(h) => h,
            Err(answer) => return Ok(answer),
        };

        // `(column, $n expression)` pairs, values bound as JSON text.
        let mut set: Vec<(&str, &str)> = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        if truthy(get(args, "name")) {
            set.push(("name", "text"));
            binds.push(param(&args["name"]));
        }
        // `!== undefined`: a JSON `null` is defined and clears the column.
        if let Some(v) = get(args, "description") {
            set.push(("description", "text"));
            binds.push(param(v));
        }
        if let Some(v) = get(args, "is_enabled") {
            set.push(("is_enabled", "bool"));
            binds.push(param(v));
        }

        let mut trigger_config: Option<Map<String, Value>> = None;
        if truthy(get(args, "cron_expression")) {
            let mut c = existing["triggerConfig"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            c.insert("cronExpression".into(), args["cron_expression"].clone());
            trigger_config = Some(c);
        }
        let mut action_config: Option<Map<String, Value>> = None;
        if let Some(v) = get(args, "notify_message") {
            let mut c = existing["actionConfig"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            c.insert("notifyMessage".into(), v.clone());
            action_config = Some(c);
        }
        if let Some(v) = get(args, "agent_prompt") {
            let mut c = action_config.take().unwrap_or_else(|| {
                existing["actionConfig"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
            });
            c.insert("agentPrompt".into(), v.clone());
            action_config = Some(c);
        }

        // `HookManager.updateHook`: a new trigger config recomputes the next
        // run, whatever the trigger type.
        let mut next_run_at = None;
        if let Some(c) = &trigger_config {
            if truthy(c.get("scheduledAt")) {
                next_run_at = Some(js_date(&c["scheduledAt"]).ok_or_else(invalid_time)?);
            } else if truthy(c.get("cronExpression")) {
                next_run_at = Some(next_run(&c["cronExpression"])?);
            }
        }
        if let Some(c) = action_config {
            set.push(("action_config", "jsonb"));
            binds.push(param(&Value::Object(c)));
        }
        if let Some(at) = next_run_at {
            set.push(("next_run_at", "timestamptz"));
            binds.push(Value::String(at).to_string());
        }
        if let Some(mut c) = trigger_config {
            for key in [
                "heartbeatDayKey",
                "heartbeatRunsToday",
                "heartbeatSeen",
                "heartbeatPermissionNotified",
                "heartbeatInFlightUntil",
                "heartbeatInFlightToken",
                "watchState",
                "runState",
            ] {
                c.remove(key);
            }
            set.push(("trigger_config", "server_keys"));
            binds.push(param(&Value::Object(c)));
        }

        let mut assignments: Vec<String> = set
            .iter()
            .enumerate()
            .map(|(i, (column, how))| {
                let n = i + 1;
                match *how {
                    "bool" => format!("{column} = (${n}::jsonb #>> '{{}}')::boolean"),
                    "jsonb" => format!("{column} = ${n}::jsonb"),
                    "timestamptz" => format!("{column} = (${n}::jsonb #>> '{{}}')::timestamptz"),
                    "server_keys" => format!(
                        "{column} = ${n}::jsonb || coalesce((SELECT jsonb_object_agg(kv.key, kv.value) \
                         FROM jsonb_each(trigger_config) AS kv WHERE kv.key IN ({SERVER_KEYS})), '{{}}'::jsonb)"
                    ),
                    _ => format!("{column} = ${n}::jsonb #>> '{{}}'"),
                }
            })
            .collect();
        assignments.push("updated_at = now()".into());
        let sql = format!(
            "UPDATE hooks SET {} WHERE id = ${}::uuid RETURNING {ROW}",
            assignments.join(", "),
            binds.len() + 1
        );
        let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for b in &binds {
            q = q.bind(b);
        }
        let row = q
            .bind(existing["id"].as_str().unwrap_or_default())
            .fetch_optional(&self.db)
            .await
            .map_err(|e| db_failure(&e))?;
        let hook = row
            .as_deref()
            .map(parse)
            .transpose()?
            .unwrap_or(Value::Null);
        let mut out = Map::new();
        // `hook?.x`: a row deleted meanwhile leaves the members undefined.
        for (key, member) in [("id", "id"), ("name", "name"), ("isEnabled", "isEnabled")] {
            if let Some(v) = hook.get(member) {
                out.insert(key.into(), v.clone());
            }
        }
        let name = hook
            .get("name")
            .map_or_else(|| "undefined".into(), js_string);
        out.insert("message".into(), json!(format!("Updated hook \"{name}\"")));
        Ok(Value::Object(out))
    }

    async fn delete_hook(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let existing = match self.owned(args, ctx).await? {
            Ok(h) => h,
            Err(answer) => return Ok(answer),
        };
        let gone = sqlx::query("DELETE FROM hooks WHERE id = $1::uuid")
            .bind(existing["id"].as_str().unwrap_or_default())
            .execute(&self.db)
            .await
            .map_err(|e| db_failure(&e))?
            .rows_affected()
            > 0;
        let message = if gone {
            format!("Deleted hook \"{}\"", js_string(&existing["name"]))
        } else {
            "Failed to delete".into()
        };
        Ok(json!({ "deleted": gone, "message": message }))
    }

    async fn toggle_hook(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let existing = match self.owned(args, ctx).await? {
            Ok(h) => h,
            Err(answer) => return Ok(answer),
        };
        let enabled = &args["enabled"];
        if truthy(Some(enabled)) {
            resume_schedule(&self.db, existing["id"].as_str().unwrap_or_default())
                .await
                .map_err(|e| db_failure(&e))?;
        }
        sqlx::query(
            "UPDATE hooks SET is_enabled = ($1::jsonb #>> '{}')::boolean, updated_at = now(),
                trigger_config = CASE WHEN ($1::jsonb #>> '{}')::boolean
                    THEN trigger_config - 'proposal' ELSE trigger_config END
             WHERE id = $2::uuid",
        )
        .bind(param(enabled))
        .bind(existing["id"].as_str().unwrap_or_default())
        .execute(&self.db)
        .await
        .map_err(|e| db_failure(&e))?;
        let state = if truthy(Some(enabled)) {
            "enabled"
        } else {
            "disabled"
        };
        Ok(json!({
            "id": args["id"], "enabled": enabled,
            "message": format!("Hook \"{}\" {state}", js_string(&existing["name"])),
        }))
    }

    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        match name {
            "list_hooks" => self.list_hooks(ctx).await,
            "create_hook" => self.create_hook(args, ctx).await,
            "propose_schedule" => self.propose_schedule(args, ctx).await,
            "update_hook" => self.update_hook(args, ctx).await,
            "delete_hook" => self.delete_hook(args, ctx).await,
            "toggle_hook" => self.toggle_hook(args, ctx).await,
            other => Err(ToolError::Failed(format!("Unknown tool: {other}"))),
        }
    }
}

impl ToolGroup for Scheduling {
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
            .block_on(self.run_async(name, args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_to_string_is_javascript_date_text_in_utc() {
        // Only meaningful under TZ=UTC, as the parity test runs; else the
        // offset differs and the zone name is dropped.
        if Local::now().offset().local_minus_utc() == 0 {
            assert_eq!(
                date_to_string("2026-11-27T09:05:00.000Z"),
                "Fri Nov 27 2026 09:05:00 GMT+0000 (Coordinated Universal Time)"
            );
        }
        assert_eq!(date_to_string("nope"), "Invalid Date");
    }

    #[test]
    fn js_date_reads_iso_and_refuses_the_rest() {
        assert_eq!(
            js_date(&json!("2026-12-01T08:00:00+01:00")).as_deref(),
            Some("2026-12-01T07:00:00.000Z")
        );
        assert_eq!(js_date(&json!("tomorrow")), None);
        assert_eq!(js_date(&json!(5)), None);
    }

    #[test]
    fn params_bind_as_node_postgres_sends_them() {
        assert_eq!(param(&json!("a\"b")), r#""a\"b""#);
        assert_eq!(param(&json!(3)), "3");
        assert_eq!(param(&json!(3.0)), "3");
        assert_eq!(param(&json!(3e0)), "3");
        assert_eq!(param(&json!({ "n": 2.0 })), r#"{"n":2}"#);
        assert_eq!(param(&Value::Null), "null");
    }
}
