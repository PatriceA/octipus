//! The `protection` tool group (src/tools/protection/index.ts): an agent
//! raises the protection level of a document, case, record or mail message
//! (`setProtectionLevel(reposFor(context), kind, id, level, 'agent')`,
//! src/core/protection/levels.ts) and the session's level with it.

use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::pipeline::workspace::is_uuid;

const ID: &str = "protection";

/// `PROTECTED_ENTITIES` and the table each one is stored in.
const ENTITIES: [(&str, &str); 4] = [
    ("document", "documents"),
    ("case", "cases"),
    ("record", "records"),
    ("mail", "mail_messages"),
];

/// `PROTECTION_LEVEL_LABELS`.
const LABELS: [&str; 4] = [
    "Public",
    "Internal",
    "Confidential",
    "Strictly confidential",
];

const PERMISSIONS: &[Permission] = &[Permission {
    action: "raise",
    description: "Raise the protection level of content (never lower it)",
    default_level: Level::Allow,
    dangerous: false,
}];

pub(crate) struct Protection {
    db: PgPool,
    handlers: Vec<Handler>,
}

impl Protection {
    pub(crate) fn new(db: PgPool) -> Self {
        let parameters = json!({
            "type": "object",
            "properties": {
                "kind": { "type": "string", "description": "What it is", "enum": ENTITIES.map(|(e, _)| e) },
                "id": { "type": "string", "description": "Its id" },
                "level": { "type": "number", "description": "The new level, 1-4, at least the current one", "enum": [1, 2, 3, 4] },
                "reason": { "type": "string", "description": "Why, in a few words (for the owner)" },
            },
            "required": ["kind", "id", "level"],
        });
        Self {
            db,
            handlers: vec![Handler {
                name: "raise_protection_level",
                description: "Raise the protection level of a document, case, record or mail message. Levels: 1 public, 2 internal, 3 confidential (personal data), 4 strictly confidential (health, HR, legal, special categories). Raise only; only a person can lower a level.",
                parameters,
                permission_action: "raise",
            }],
        }
    }

    /// `reposFor(context)`'s personal rows (a native turn is personal: its
    /// `ToolContext` never carries a space) on alias `t` (`$1` user, `$2`
    /// workspace), as `routes::protection` reads them.
    fn rows(table: &str) -> String {
        let owner = crate::routes::cases::owner("t").replace("$3", "false");
        if table == "documents" {
            owner.replace("t.user_id = $1::uuid", "t.user_id = $1")
        } else {
            owner
        }
    }

    /// The stored level (`None`: out of scope, `Some(None)`: unclear).
    async fn stored(
        &self,
        table: &str,
        ctx: &ToolContext,
        id: &str,
    ) -> Result<Option<Option<i64>>, ToolError> {
        if !is_uuid(id) {
            return Ok(None);
        }
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT t.protection_level::int8 FROM {table} t WHERE t.id = $3::uuid AND {} LIMIT 1",
            Self::rows(table)
        )))
        .bind(&ctx.user_id)
        .bind(ctx.workspace_id.as_deref())
        .bind(id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))
    }

    async fn raise(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let fail = |m: String| Err(ToolError::Failed(m));
        let kind = args.get("kind").and_then(Value::as_str).unwrap_or_default();
        let Some(&(entity, table)) = ENTITIES.iter().find(|(e, _)| *e == kind) else {
            return fail(format!("Unknown kind: {}", js_string(args.get("kind"))));
        };
        let id = js_string(args.get("id"));
        let level = js_number(args.get("level"));
        if !(level.fract() == 0.0 && (1.0..=4.0).contains(&level)) {
            return fail("A protection level is 1, 2, 3 or 4".into());
        }
        #[allow(clippy::cast_possible_truncation)]
        let level = level as i64;
        let Some(stored) = self.stored(table, ctx, &id).await? else {
            return fail(format!("{entity} not found"));
        };
        let from = effective(stored);
        if level < from {
            return fail(format!(
                "Only a person can lower a protection level (it is {from})"
            ));
        }
        let touch = if table == "documents" {
            ""
        } else {
            ", updated_at = now()"
        };
        let written = sqlx::query(AssertSqlSafe(format!(
            "UPDATE {table} t SET protection_level = $4::int2{touch}
             WHERE t.id = $3::uuid AND {} AND coalesce(t.protection_level, 4) <= $4",
            Self::rows(table)
        )))
        .bind(&ctx.user_id)
        .bind(ctx.workspace_id.as_deref())
        .bind(&id)
        .bind(level)
        .execute(&self.db)
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?
        .rows_affected();
        if written == 0 {
            // Gone meanwhile, or raised above the asked level meanwhile.
            return match self.stored(table, ctx, &id).await? {
                None => fail(format!("{entity} not found")),
                Some(now) => fail(format!(
                    "Only a person can lower a protection level (it is {})",
                    effective(now)
                )),
            };
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let raised = level as u8;
        crate::routes::plugin_host::raise_session_level(
            &self.db,
            Some(ctx.session_id.as_str()),
            raised,
        )
        .await;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let label = LABELS[(level - 1) as usize];
        Ok(json!({
            "entity": entity, "id": id, "from": from, "level": level,
            "effective": level, "label": label,
        }))
    }
}

/// `effectiveProtectionLevel`: unclear (null or out of range) is 4.
fn effective(level: Option<i64>) -> i64 {
    level.filter(|l| (1..=4).contains(l)).unwrap_or(4)
}

/// `String(v)` (`undefined` for a missing value).
fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// `Number(v)` for the shapes a model sends.
fn js_number(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = octipus_models::js::trim(s);
            if t.is_empty() {
                0.0
            } else {
                t.parse().unwrap_or(f64::NAN)
            }
        }
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Null) => 0.0,
        _ => f64::NAN,
    }
}

impl ToolGroup for Protection {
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
            "raise_protection_level" => rt.block_on(self.raise(args, ctx)),
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_and_level_coercion_match_node() {
        assert!((js_number(Some(&json!("3"))) - 3.0).abs() < f64::EPSILON);
        assert!(js_number(Some(&json!("x"))).is_nan());
        assert!(js_number(Some(&json!(null))).abs() < f64::EPSILON);
        assert_eq!(effective(None), 4);
        assert_eq!(js_string(None), "undefined");
    }
}
