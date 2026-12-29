//! The `project_connections` tool group: an agent that works for a member of
//! a shared space reads through the MCP servers connected to that space
//! ([`crate::space_bridge`]). Only the tools an owner released for reading,
//! only in a conversation a person started. The member needs no login for the
//! server and never sees its address.

use std::sync::Arc;

use octipus_agent::wrap_untrusted;
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::session_level::{SessionLevels, raised_level};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::route::{Front, block, failed, schema, str_arg};
use crate::AppState;
use crate::pipeline::Workspace;
use crate::space_bridge::{self, Row};

pub(crate) const ID: &str = "project_connections";

/// Of an answer, for the model. Below the size at which tool output is saved
/// to the workspace: what is read here stays in the conversation.
const MAX_CHARS: usize = 24_000;

const PERMISSIONS: &[Permission] = &[Permission {
    action: "read",
    description: "Read through the connections of a shared space",
    default_level: Level::Allow,
    dangerous: false,
}];

struct ProjectConnections {
    front: Front,
    levels: SessionLevels,
    /// The protection module is on.
    protection_on: bool,
    handlers: Vec<Handler>,
}

fn handlers() -> Vec<Handler> {
    let text = |description: &str| json!({ "type": "string", "description": description });
    vec![
        Handler {
            name: "list",
            description: "List the outside systems this shared project is connected to and the tools you may read with. With connection, also the arguments each of its tools takes. Look here before project_connections__read.",
            parameters: schema(
                &json!({ "connection": text("Name of one connection, to see the arguments of its tools") }),
                &[],
            ),
            permission_action: "read",
        },
        Handler {
            name: "read",
            description: "Read from an outside system this shared project is connected to, with one of its tools from project_connections__list. Several reads can run at once.",
            parameters: schema(
                &json!({
                    "connection": text("Name of the connection"),
                    "tool": text("Name of the tool, as listed"),
                    "arguments": { "type": "object", "description": "What the tool takes, as listed" },
                }),
                &["connection", "tool"],
            ),
            permission_action: "read",
        },
    ]
}

/// The space's connections that can be used now and have a released tool.
async fn readable(db: &PgPool, space: &str) -> Result<Vec<(Row, Vec<Value>)>, sqlx::Error> {
    let tools: Vec<(String, String)> = sqlx::query_as(
        "SELECT connection_id::text, definition::text FROM space_connection_tools
          WHERE workspace_id = $1::uuid ORDER BY name",
    )
    .bind(space)
    .fetch_all(db)
    .await?;
    Ok(space_bridge::rows(db, space)
        .await?
        .into_iter()
        .filter(Row::active)
        .map(|row| {
            let own = tools
                .iter()
                .filter(|(id, _)| *id == row.id)
                .filter_map(|(_, definition)| serde_json::from_str(definition).ok())
                .collect::<Vec<Value>>();
            (row, own)
        })
        .filter(|(_, tools)| !tools.is_empty())
        .collect())
}

fn may_run(role: &str) -> bool {
    matches!(role, "owner" | "editor" | "commenter")
}

/// The group's tools for a turn of `user` in `workspace`, naming what is
/// connected; none where nothing can be read.
pub(crate) async fn specs(
    db: &PgPool,
    user: &str,
    workspace: Option<&str>,
) -> Vec<octipus_models::ToolSpec> {
    let Some(space) = workspace else {
        return Vec::new();
    };
    let found = async {
        let role: Option<String> = sqlx::query_scalar(
            "SELECT m.role FROM workspace_members m JOIN workspaces w ON w.id = m.workspace_id
              WHERE w.id::text = $1 AND w.kind = 'shared' AND m.user_id::text = $2",
        )
        .bind(space)
        .bind(user)
        .fetch_optional(db)
        .await?;
        if role.is_some_and(|r| may_run(&r)) {
            readable(db, space).await
        } else {
            Ok(Vec::new())
        }
    };
    let connections = match found.await {
        Ok(connections) => connections,
        Err(err) => {
            tracing::error!(%err, "The connections of a space could not be read; the turn goes on without them");
            return Vec::new();
        }
    };
    if connections.is_empty() {
        return Vec::new();
    }
    let names: Vec<String> = connections
        .iter()
        .map(|(row, _)| format!("\"{}\"", row.name))
        .collect();
    handlers()
        .into_iter()
        .map(|h| octipus_models::ToolSpec {
            name: format!("{ID}__{}", h.name),
            description: format!("{} Connected: {}.", h.description, names.join(", ")),
            parameters: h.parameters,
            strict: false,
        })
        .collect()
}

/// The text of an MCP answer. What is no text is only named.
fn text_of(result: &Value) -> String {
    let mut parts: Vec<String> = result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|block| match (block["type"].as_str(), &block["text"]) {
            (Some("text"), Value::String(text)) => text.clone(),
            (Some("resource"), _) if block["resource"]["text"].is_string() => {
                block["resource"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            }
            (kind, _) => format!("[{} not shown]", kind.unwrap_or("content")),
        })
        .collect();
    if parts.is_empty()
        && let Some(data) = result.get("structuredContent")
    {
        parts.push(data.to_string());
    }
    cut(parts.join("\n"), "the answer has", "Ask for less at once.")
}

/// `text`, not longer than [`MAX_CHARS`]; one that is cut says so.
fn cut(text: String, what: &str, hint: &str) -> String {
    match text.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => format!(
            "{}\n[Cut here: {what} {} characters. {hint}]",
            &text[..end],
            text.chars().count()
        ),
        None => text,
    }
}

/// The group for one turn; the protection module is on or off.
pub(crate) fn group(state: &Arc<AppState>, db: PgPool, protection_on: bool) -> Arc<dyn ToolGroup> {
    Arc::new(ProjectConnections {
        front: Front::new(Arc::clone(state)),
        levels: SessionLevels::new(db, protection_on),
        protection_on,
        handlers: handlers(),
    })
}

impl ProjectConnections {
    fn db(&self) -> Result<&PgPool, ToolError> {
        self.front.state.db().map_err(|e| failed(e.to_string()))
    }

    /// The space of the call, if its member may read there now.
    async fn space(&self, ctx: &ToolContext) -> Result<String, ToolError> {
        let by_person = ctx.trigger == "user"
            && !ctx.remote_trigger
            && ctx.pipeline_id.is_none()
            && !ctx.session_id.is_empty();
        if !ctx.in_space || !by_person {
            return Err(failed(
                "The connections of a shared project can only be used in a conversation that a person started there.",
            ));
        }
        match self.front.principal(ctx).await?.workspace {
            Some(Workspace::Shared { archived: true, .. }) => {
                Err(failed("This space is archived."))
            }
            Some(Workspace::Shared { id, role, .. }) if may_run(&role) => Ok(id),
            _ => Err(failed(
                "Your role in this space does not allow its connections.",
            )),
        }
    }

    async fn list(&self, space: &str, only: Option<&str>) -> Result<Value, ToolError> {
        let connections = readable(self.db()?, space)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let listed: Vec<Value> = connections
            .iter()
            .filter(|(row, _)| only.is_none_or(|name| same(&row.name, name)))
            .map(|(row, tools)| {
                let tools: Vec<Value> = tools
                    .iter()
                    .map(|tool| {
                        let mut shown = json!({
                            "name": tool["name"],
                            "description": tool["description"],
                        });
                        if only.is_some() {
                            shown["arguments"] = tool["inputSchema"].clone();
                        }
                        shown
                    })
                    .collect();
                json!({
                    "connection": row.name,
                    "protectionLevel": row.protection_level,
                    "tools": tools,
                })
            })
            .collect();
        if listed.is_empty() {
            return Err(failed(match only {
                Some(name) => unknown(name),
                None => "Nothing is connected to this project that you can read.".to_owned(),
            }));
        }
        let hint = if only.is_some() {
            "The rest cannot be shown here."
        } else {
            "Name one connection to see its tools."
        };
        let text = cut(format!("{:#}", Value::Array(listed)), "the list has", hint);
        Ok(Value::String(wrap_untrusted("project connections", &text)))
    }

    async fn read(
        &self,
        space: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let name = str_arg(args, "connection").unwrap_or_default();
        let tool = str_arg(args, "tool").unwrap_or_default();
        let arguments = match args.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => return Err(failed("arguments must be an object")),
        };
        let row = space_bridge::rows(self.db()?, space)
            .await
            .map_err(|e| failed(e.to_string()))?
            .into_iter()
            .find(|row| same(&row.name, name))
            .ok_or_else(|| failed(unknown(name)))?;
        if let Some(why) = row.unusable() {
            return Err(failed(why));
        }
        self.fits(&row, ctx).await?;
        // Before the call: also an error can carry what the server knows.
        let raise = |level: i16| self.levels.raise(&ctx.session_id, Some(i64::from(level)));
        raise(row.protection_level);
        let answer = space_bridge::read(&self.front.state, &row.id, tool, arguments, async |now| {
            // The conversation or the connection may have another level by now.
            self.fits(now, ctx)
                .await
                .map_err(|e| e.message().to_owned())
        })
        .await;
        // The level may have been set higher while the server was asked. An
        // answer whose level is no longer known goes nowhere.
        let now = space_bridge::row(self.db()?, &row.id)
            .await
            .map_err(|e| failed(e.to_string()))?
            .ok_or_else(|| failed(unknown(name)))?;
        raise(now.protection_level);
        self.levels.settle().await;
        let result = answer
            .map_err(|trouble| failed(wrap_untrusted("project connection", &trouble.message)))?;
        let text = wrap_untrusted("project connection", &text_of(&result));
        if result["isError"] == true {
            return Err(failed(text));
        }
        Ok(Value::String(text))
    }

    /// What the model asks for leaves this Octipus, so a conversation with
    /// better protected content does not reach a connection for less.
    async fn fits(&self, row: &Row, ctx: &ToolContext) -> Result<(), ToolError> {
        if !self.protection_on {
            return Ok(());
        }
        let stored: Option<i16> = sqlx::query_scalar(
            "SELECT coalesce(protection_level, 1)::int2 FROM sessions WHERE id::text = $1",
        )
        .bind(&ctx.session_id)
        .fetch_optional(self.db()?)
        .await
        .map_err(|e| failed(e.to_string()))?;
        let session =
            i64::from(stored.unwrap_or(1)).max(raised_level(&ctx.session_id).unwrap_or(1));
        let level = row.protection_level;
        if session <= i64::from(level) {
            return Ok(());
        }
        Err(failed(format!(
            "This conversation holds content of protection level {session}, and \"{}\" is set to level {level}. So nothing is sent to it from here. A new conversation can use it.",
            row.name
        )))
    }
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.trim().to_lowercase()
}

fn unknown(name: &str) -> String {
    format!(
        "This project has no connection \"{name}\" that you can read. project_connections__list shows what there is."
    )
}

impl ToolGroup for ProjectConnections {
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
        block(async {
            let space = self.space(ctx).await?;
            match name {
                "list" => {
                    let only = str_arg(args, "connection").filter(|s| !s.trim().is_empty());
                    self.list(&space, only).await
                }
                "read" => self.read(&space, args, ctx).await,
                other => Err(failed(format!("Unknown function: {other}"))),
            }
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_its_text_and_is_cut_visibly() {
        let two = json!({"content": [
            {"type": "text", "text": "a"}, {"type": "image", "data": "x"}, {"type": "text", "text": "b"}]});
        assert_eq!(text_of(&two), "a\n[image not shown]\nb");
        assert_eq!(
            text_of(&json!({"content": [], "structuredContent": {"n": 1}})),
            "{\"n\":1}"
        );
        let long = "ä".repeat(MAX_CHARS + 1);
        let cut = text_of(&json!({"content": [{"type": "text", "text": long}]}));
        assert!(cut.contains(&format!("the answer has {} characters", MAX_CHARS + 1)));
        assert!(cut.starts_with(&"ä".repeat(MAX_CHARS)) && cut.len() < long.len() + 100);
    }
}
