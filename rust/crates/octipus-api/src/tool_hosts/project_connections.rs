//! The `project_connections` tool group: an agent that works for a member of
//! a shared space reads through the MCP servers connected to that space
//! ([`crate::space_bridge`]) and proposes changes there
//! ([`crate::connection_changes`]). Only the tools an owner released, only in
//! a conversation a person started. The member needs no login for the server
//! and never sees its address.

use std::sync::Arc;

use octipus_agent::wrap_untrusted;
use octipus_models::content::Content;
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::session_level::SessionLevels;
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::route::{Front, block, failed, schema, str_arg};
use crate::AppState;
use crate::connection_changes::{self, filing};
use crate::pipeline::Workspace;
use crate::protection_policy::level_of;
use crate::space_bridge::{self, Mode, Release, Row};

pub(crate) const ID: &str = "project_connections";

/// Of an answer, for the model. Below the size at which tool output is saved
/// to the workspace: what is read here stays in the conversation.
const MAX_CHARS: usize = 24_000;

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "Read through the connections of a shared space",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "propose",
        description: "Propose changes through the connections of a shared space. They run only after an owner or editor approved them",
        default_level: Level::Allow,
        dangerous: false,
    },
];

struct ProjectConnections {
    front: Front,
    levels: SessionLevels,
    /// The protection module is on.
    protection_on: bool,
    /// A person asked for this turn, so it may propose something for them.
    may_propose: bool,
    handlers: Vec<Handler>,
}

fn handlers() -> Vec<Handler> {
    let text = |description: &str| json!({ "type": "string", "description": description });
    vec![
        Handler {
            name: "list",
            description: "List the outside systems this shared project is connected to and its tools: with use \"read\" you may read, with use \"propose\" you may propose changes. With connection, also the arguments each of its tools takes. Look here before the other tools of this group.",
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
        Handler {
            name: "propose",
            description: "Propose a change in an outside system this shared project is connected to, with its tools marked \"propose\". This does not execute anything: an owner or editor of the project has to approve it on the page Changes, and then Octipus makes exactly these calls, in this order. Give complete, final arguments; read the current entry first. Every member of the project except guests can read the proposal, with its reason and arguments, also if this conversation is private; leave out what they should not see. Calls that belong together go into one proposal. Never say that a proposed change is done.",
            parameters: schema(
                &json!({
                    "connection": text("Name of the connection"),
                    "reason": text("For the person who approves: what this changes and why, in one to three sentences"),
                    "calls": {
                        "type": "array", "minItems": 1, "maxItems": 20,
                        "items": schema(
                            &json!({
                                "tool": text("Name of the tool, as listed"),
                                "arguments": { "type": "object", "description": "Everything the tool takes, as listed" },
                            }),
                            &["tool", "arguments"],
                        ),
                    },
                    "replaces": { "type": "integer", "description": "Number of an earlier change of the same person that this one replaces, such as one that was returned with a comment" },
                }),
                &["connection", "reason", "calls"],
            ),
            permission_action: "propose",
        },
        Handler {
            name: "changes",
            description: "Show the changes proposed for the outside systems of this shared project and what became of them. With number, one of them in full: its calls, the comment of whoever decided, and what the system answered.",
            parameters: schema(
                &json!({ "number": { "type": "integer", "description": "Number of one change" } }),
                &[],
            ),
            permission_action: "read",
        },
    ]
}

/// The space's connections that can be used now and have a released tool.
async fn usable(db: &PgPool, space: &str) -> Result<Vec<(Row, Vec<Release>)>, sqlx::Error> {
    let mut found = Vec::new();
    for row in space_bridge::rows(db, space).await? {
        if row.active() {
            let tools = space_bridge::releases(db, &row.id).await?;
            if !tools.is_empty() {
                found.push((row, tools));
            }
        }
    }
    Ok(found)
}

async fn has_changes(db: &PgPool, space: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM space_changes WHERE workspace_id = $1::uuid)")
        .bind(space)
        .fetch_one(db)
        .await
}

/// Who may read here may also propose.
fn may_run(role: &str) -> bool {
    connection_changes::may_propose(role)
}

/// The group's tools for a turn of `user` in `workspace`, naming what is
/// connected; none where nothing can be used. Only a turn that a person asked
/// for (`may_propose`) can propose.
pub(crate) async fn specs(
    db: &PgPool,
    user: &str,
    workspace: Option<&str>,
    may_propose: bool,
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
            Ok::<_, sqlx::Error>((usable(db, space).await?, has_changes(db, space).await?))
        } else {
            Ok((Vec::new(), false))
        }
    };
    let (connections, changes) = match found.await {
        Ok(connections) => connections,
        Err(err) => {
            tracing::error!(%err, "The connections of a space could not be read; the turn goes on without them");
            return Vec::new();
        }
    };
    let with = |mode: Option<Mode>| -> Vec<String> {
        connections
            .iter()
            .filter(|(_, tools)| mode.is_none_or(|m| tools.iter().any(|t| t.is(m))))
            .map(|(row, _)| format!("\"{}\"", row.name))
            .collect()
    };
    handlers()
        .into_iter()
        .filter_map(|h| {
            let names = match h.name {
                "read" => with(Some(Mode::Read)),
                "propose" if may_propose => with(Some(Mode::Propose)),
                "propose" => Vec::new(),
                "changes" => return changes.then_some((h, String::new())),
                _ => with(None),
            };
            (!names.is_empty()).then(|| (h, format!(" Connected: {}.", names.join(", "))))
        })
        .map(|(h, names)| octipus_models::ToolSpec {
            name: format!("{ID}__{}", h.name),
            description: format!("{}{names}", h.description),
            parameters: h.parameters,
            strict: false,
        })
        .collect()
}

/// The text of an MCP answer. What is no text is only named.
pub(crate) fn text_of(result: &Value) -> String {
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

/// The group for one turn; the protection module is on or off, and a person
/// asked for the turn or not.
pub(crate) fn group(
    state: &Arc<AppState>,
    db: PgPool,
    protection_on: bool,
    may_propose: bool,
) -> Arc<dyn ToolGroup> {
    Arc::new(ProjectConnections {
        front: Front::new(Arc::clone(state)),
        levels: SessionLevels::new(db, protection_on),
        protection_on,
        may_propose,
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
        let connections = usable(self.db()?, space)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let listed: Vec<Value> = connections
            .iter()
            .filter(|(row, _)| only.is_none_or(|name| same(&row.name, name)))
            .map(|(row, tools)| {
                let tools: Vec<Value> = tools
                    .iter()
                    .map(|release| {
                        let tool: Value =
                            serde_json::from_str(&release.definition).unwrap_or(Value::Null);
                        let mut shown = json!({
                            "name": tool["name"],
                            "description": tool["description"],
                            "use": release.mode,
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
                None => "Nothing is connected to this project that you can use.".to_owned(),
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

    /// The connection called `name`, if it can be used now.
    async fn connection(&self, space: &str, name: &str) -> Result<Row, ToolError> {
        let row = space_bridge::rows(self.db()?, space)
            .await
            .map_err(|e| failed(e.to_string()))?
            .into_iter()
            .find(|row| same(&row.name, name))
            .ok_or_else(|| failed(unknown(name)))?;
        match row.unusable() {
            Some(why) => Err(failed(why)),
            None => Ok(row),
        }
    }

    async fn propose(
        &self,
        space: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if !self.may_propose {
            return Err(failed(
                "Nobody asked for this answer, so nothing can be proposed in their name. Whoever wants the change has to ask for it.",
            ));
        }
        let row = self
            .connection(space, str_arg(args, "connection").unwrap_or_default())
            .await?;
        self.fits(&row, ctx).await?;
        let calls = args.get("calls").and_then(Value::as_array);
        let calls: Option<Vec<filing::Wanted>> = calls
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|call| {
                Some(filing::Wanted {
                    tool: call.get("tool")?.as_str()?.to_owned(),
                    arguments: match call.get("arguments") {
                        None | Some(Value::Null) => Map::new(),
                        Some(Value::Object(arguments)) => arguments.clone(),
                        Some(_) => return None,
                    },
                })
            })
            .collect();
        let calls = calls.ok_or_else(|| {
            failed("Each of calls has a tool and arguments, which are an object.")
        })?;
        let replaces = match args.get("replaces") {
            None | Some(Value::Null) => None,
            Some(n) => Some(number(n)?),
        };
        // Reading the entries now can tell something, if only in an error.
        let raise = || async {
            self.levels
                .raise(&ctx.session_id, Some(i64::from(row.protection_level)));
            self.levels.settle().await;
        };
        raise().await;
        let filed = filing::propose(
            &self.front.state,
            ctx.into(),
            &row,
            str_arg(args, "reason").unwrap_or_default(),
            replaces,
            calls,
            async |now: &Row| {
                self.fits(now, ctx)
                    .await
                    .map_err(|e| e.message().to_owned())
            },
        )
        .await;
        let number = filed.map_err(|refusal| {
            failed(format!(
                "Nothing was proposed. {}",
                wrap_untrusted("project connection", &refusal.text())
            ))
        })?;
        Ok(Value::String(format!(
            "Not executed yet. This is change #{number} for \"{}\" and waits until an owner or editor of this space approves it on the page Changes. Every member of this space except guests can read it, with its reason and arguments. Tell the person that it is proposed, not done, and who can read it.",
            row.name
        )))
    }

    async fn changes(
        &self,
        space: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let db = self.db()?;
        let bad = |e: sqlx::Error| failed(e.to_string());
        let one = match args.get("number") {
            None | Some(Value::Null) => None,
            Some(n) => Some(number(n)?),
        };
        let Some(one) = one else {
            let found = connection_changes::select(
                db,
                "workspace_id = $1::uuid ORDER BY number DESC LIMIT 30",
                (space, ""),
            )
            .await
            .map_err(bad)?;
            let listed: Vec<Value> = found
                .iter()
                .map(|c| {
                    json!({
                        "number": c.number, "connection": c.connection_name, "state": c.state,
                        "callsDone": c.made, "callsInAll": c.planned, "proposedAt": c.created_at,
                        "byThisPerson": c.requester_id.as_deref() == Some(ctx.user_id.as_str()),
                    })
                })
                .collect();
            return Ok(Value::String(wrap_untrusted(
                "project changes",
                &format!("{:#}", Value::Array(listed)),
            )));
        };
        let found = connection_changes::select(
            db,
            "workspace_id = $1::uuid AND number = $2::int",
            (space, &one.to_string()),
        )
        .await
        .map_err(bad)?
        .pop()
        .ok_or_else(|| failed(format!("This project has no change #{one}.")))?;
        let calls = connection_changes::calls(db, &found.id)
            .await
            .map_err(bad)?;
        // It holds what was read there and what the system answered: at least
        // as protected as it was then, whatever became of the connection.
        let now = space_bridge::row(db, &found.connection_id)
            .await
            .map_err(bad)?;
        let level = calls
            .iter()
            .filter_map(|c| c.answer_level)
            .chain(now.map(|r| r.protection_level))
            .fold(found.protection_level, i16::max);
        self.levels.raise(&ctx.session_id, Some(i64::from(level)));
        self.levels.settle().await;
        let calls: Vec<Value> = calls
            .iter()
            .map(|c| {
                json!({
                    "tool": c.tool, "arguments": serde_json::from_str::<Value>(&c.arguments).unwrap_or(Value::Null),
                    "state": c.state, "answer": c.result,
                })
            })
            .collect();
        let shown = json!({
            "number": found.number, "connection": found.connection_name, "state": found.state,
            "why": found.state_reason, "reason": found.reason, "comment": found.comment,
            "happened": found.happened, "note": found.resolution_note, "calls": calls,
        });
        let text = cut(
            format!("{shown:#}"),
            "the change has",
            "The page Changes shows all of it.",
        );
        Ok(Value::String(wrap_untrusted("project changes", &text)))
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
        let row = self.connection(space, name).await?;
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
        let session = level_of(self.db()?, &Content::of_session(&ctx.session_id)).await;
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

fn number(v: &Value) -> Result<i32, ToolError> {
    v.as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| failed("The number of a change is a whole number."))
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.trim().to_lowercase()
}

fn unknown(name: &str) -> String {
    format!(
        "This project has no connection \"{name}\" that you can use. project_connections__list shows what there is."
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
                // Filed or not, in one transaction: a refusal leaves nothing.
                "propose" => self
                    .propose(&space, args, ctx)
                    .await
                    .map_err(|e| ToolError::NotExecuted(e.message().to_owned())),
                "changes" => self.changes(&space, args, ctx).await,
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
