//! The gateway's slash-command registry: Node's `CommandRegistry` with its
//! built-in commands (src/core/gateway/commands.ts) and `handleCommand`
//! (src/core/gateway/message-handler.ts), answering `command` frames with
//! `command.result`.
//!
//! Commands whose runtime is not in Rust yet are recorded deviations
//! (docs/handoffs/f70ad975.md): `/mcp` and `/reload-extensions` answer as
//! Node does with no MCP server and no extension loaded; `/compact` runs
//! the Rust session compaction (2f5227f8). Commands of plugin packages run
//! their tool as the user who typed them ([`crate::plugin_runtime`]);
//! extension commands are not registered.

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

use octipus_agent::agent_manager::AgentStatus;
use octipus_agent::hub::NewEvent;
use octipus_agent::work_plan::{WorkPlanState, add_plan_feedback, format_work_plan};
use octipus_models::content::Content;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::resolve::{Requester, resolve_by_name};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::compaction::serves_text;
use super::{ConnectionContext, Dispatcher, is_uuid};
use crate::gateway::Gateway;
use crate::pipeline::js_trim;

/// One registered command (`CommandDef` without its handler).
struct Def {
    name: &'static str,
    aliases: &'static [&'static str],
    description: &'static str,
    admin_only: bool,
}

const fn def(
    name: &'static str,
    aliases: &'static [&'static str],
    description: &'static str,
) -> Def {
    Def {
        name,
        aliases,
        description,
        admin_only: false,
    }
}

/// The built-in commands in Node's registration order (`/help` lists them
/// so).
static COMMANDS: &[Def] = &[
    def(
        "skills",
        &[],
        "List or select skills: /skills <id or name> always|session|auto [--global|--workspace]",
    ),
    def(
        "work-plan",
        &[],
        "Show the current plan, evidence, and feedback",
    ),
    def("work-plan-status", &[], "Compact work-plan progress"),
    def(
        "plan-feedback",
        &[],
        "Give feedback on the current work plan",
    ),
    def(
        "model",
        &[],
        "Show, set or clear this session's root agent model: /model [<name>|clear|list]",
    ),
    def("help", &["h", "?"], "List available commands"),
    def(
        "status",
        &["s"],
        "Show current session status, agents, and expert",
    ),
    def("abort", &["stop", "cancel"], "Cancel your running agents"),
    def(
        "plan",
        &[],
        "Toggle plan mode — explore and propose without changing anything. /plan on | off",
    ),
    def(
        "compact",
        &[],
        "Compact session context — summarizes history and saves to session folder. Optional: /compact <focus instructions>",
    ),
    def(
        "clear",
        &["cls", "reset"],
        "Reset rootAgent context (and clear UI display on channels that support it)",
    ),
    def(
        "sessions",
        &[],
        "List your recent sessions (TUI: /resume <n|id> reopens one)",
    ),
    def(
        "history",
        &[],
        "Replay this session's conversation (last 50 messages)",
    ),
    def(
        "cost",
        &[],
        "Show cumulative token usage and cost for this session",
    ),
    def(
        "proposals",
        &["skills-proposals"],
        "Review distilled skill/expert proposals — /proposals, /proposals approve <n>, /proposals reject <n>",
    ),
    def(
        "mcp",
        &[],
        "MCP servers — /mcp for status, /mcp reconnect [server] after restarting one",
    ),
    def("diff", &[], "Show git diff for workspace changes"),
    def(
        "changes",
        &[],
        "Review git changes in the workspace — /changes for the list, /changes <path> for a file diff",
    ),
    Def {
        admin_only: true,
        ..def(
            "reload-extensions",
            &["reload"],
            "Re-discover and reload user extensions from ~/.octipus/extensions/",
        )
    },
    def(
        "persona",
        &[],
        "Configure the rootAgent persona — name, tone, narration, free-form facts",
    ),
    def("version", &["v"], "Show Octipus version and build info"),
];

/// `CommandRegistry.get` on the name or alias.
/// A name a built-in command or its alias holds (`commandConflicts`'s host names).
pub(crate) fn is_builtin(name: &str) -> bool {
    find(&name.to_lowercase()).is_some() || name.eq_ignore_ascii_case("cancel")
}

fn find(name: &str) -> Option<&'static Def> {
    COMMANDS
        .iter()
        .find(|c| c.name == name)
        .or_else(|| COMMANDS.iter().find(|c| c.aliases.contains(&name)))
}

/// `CommandResult`: the text, and its structured form for clients that
/// render one.
#[derive(Debug, PartialEq)]
pub(super) struct Out {
    pub text: String,
    pub data: Option<Value>,
}

#[allow(clippy::unnecessary_wraps)] // the commands' common return
fn text(t: impl Into<String>) -> Result<Out, String> {
    Ok(Out {
        text: t.into(),
        data: None,
    })
}

/// What one command runs with (`CommandContext`).
struct Ctx<'a> {
    gw: &'a Gateway,
    db: &'a PgPool,
    user: &'a str,
    session: Option<&'a str>,
    client_type: &'a str,
    /// The connection's workspace (`CommandContext.workspaceId`).
    workspace: Option<&'a str>,
    /// The positional arguments (`input.split(/\s+/)` after the name).
    args: &'a [&'a str],
    raw: &'a str,
}

/// JS `\s`: Unicode `White_Space` without U+0085, plus U+FEFF.
fn js_space(c: char) -> bool {
    c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}')
}

/// `input.slice(1).trim().split(/\s+/)` of a `/command args` input.
fn split_input(input: &str) -> Vec<&str> {
    let t = js_trim(input.get(1..).unwrap_or_default());
    if t.is_empty() {
        return vec![""];
    }
    t.split(js_space).filter(|w| !w.is_empty()).collect()
}

/// `Object.values(args)`: integer-like keys ascending first, then the rest
/// in insertion order.
fn arg_values(args: &serde_json::Map<String, Value>) -> Vec<&str> {
    let index = |k: &str| {
        k.parse::<u32>()
            .ok()
            .filter(|n| *n < u32::MAX && n.to_string() == k)
    };
    let mut ints: Vec<(u32, &Value)> = args
        .iter()
        .filter_map(|(k, v)| index(k).map(|n| (n, v)))
        .collect();
    ints.sort_by_key(|(n, _)| *n);
    ints.into_iter()
        .map(|(_, v)| v)
        .chain(
            args.iter()
                .filter(|(k, _)| index(k).is_none())
                .map(|(_, v)| v),
        )
        .map(|v| v.as_str().unwrap_or_default())
        .collect()
}

/// The `/name args` input `handleCommand` builds from a `command` frame.
fn frame_input(m: &Value) -> String {
    let name = m["name"].as_str().unwrap_or_default();
    match m["args"].as_object() {
        Some(args) => format!("/{name} {}", arg_values(args).join(" ")),
        None => format!("/{name}"),
    }
}

/// `isAdminInDatabase`: an active admin per the users row, read now.
async fn is_admin(db: &PgPool, user: &str) -> Result<bool, String> {
    if !super::is_uuid(user) {
        return Ok(false);
    }
    let row: Option<bool> =
        sqlx::query_scalar("SELECT is_admin AND is_active FROM users WHERE id = $1::uuid")
            .bind(user)
            .fetch_optional(db)
            .await
            .map_err(|e| e.to_string())?;
    Ok(row == Some(true))
}

fn iso(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// `n.toLocaleString()` (en-US) of a whole number.
fn grouped(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// `s.slice(0, n)` in UTF-16 code units.
fn utf16_prefix(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// `assertNoCredentialTemplates` on a string.
fn credential_template(s: &str) -> bool {
    static RE: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\{\{\s*secret\s*:|\$\{\s*vault\s*\.").ok());
    RE.as_ref().is_some_and(|re| re.is_match(s))
}

const CREDENTIAL_REFUSAL: &str = "Vault interpolation is disabled in general tool arguments and persisted content. Policy credential-boundary blocks general interpolation. Use connections__list and connections__request (or connections__git_fetch/git_push) with a configured connection name; MCP credentials belong in operator-configured credentialConnection bindings. If no profile exists, report missing connection configuration rather than invalid credentials; do not put credential values in commands, files, URLs, plans or notes.";

/// A command whose runtime is not in Rust yet: Node's text for a handler
/// that threw.
/// `stopReply`.
fn stop_reply(stopped: usize, dropped: usize, none: &str) -> String {
    let agents = if stopped > 0 {
        format!(
            "Stopped {stopped} running agent{}",
            if stopped > 1 { "s" } else { "" }
        )
    } else {
        none.to_owned()
    };
    if dropped == 0 {
        return format!("{agents}.");
    }
    format!(
        "{agents}; {dropped} queued message{} dropped.",
        if dropped > 1 { "s" } else { "" }
    )
}

/// The chat service's slash commands (src/core/commands) over this registry.
pub(crate) struct RestCommands(pub(crate) std::sync::Weak<crate::AppState>);

/// The names `src/core/commands` serves that this registry owns (`stop` is `/abort`).
const REST_NAMES: &[&str] = &[
    "status", "stop", "clear", "compact", "model", "models", "plan", "cost", "skills", "capture",
    "todo", "docs", "eval", "intake",
];

impl octipus_agent::service::commands::CommandPort for RestCommands {
    fn run<'a>(
        &'a self,
        session_id: &'a str,
        user_id: &'a str,
        workspace: Option<&'a str>,
        input: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let state = self.0.upgrade()?;
            let db = state.db().ok()?.clone();
            // An active `/intake` takes the message (an answer, or `/cancel`) first.
            if let Some(reply) = super::intake::step(&state, &db, session_id, user_id, input).await
            {
                return Some(reply);
            }
            let name = input
                .strip_prefix('/')?
                .split_whitespace()
                .next()?
                .to_lowercase();
            if !REST_NAMES.contains(&name.as_str()) {
                return None;
            }
            // A shared channel only runs the session controls: the rest answer
            // with the member's own account data.
            if !octipus_agent::service::is_session_control_message(input)
                && matches!(
                    crate::learning::session_audience(&db, session_id).await,
                    Ok(crate::learning::Audience::Group | crate::learning::Audience::RemoteSpace)
                )
            {
                return Some("That command is not available in a shared channel, because its answer would be visible to everyone. Send it to me in a direct message.".into());
            }
            if name == "models" {
                return Some(models_table(&db, user_id).await);
            }
            let args = js_trim(input.split_once(char::is_whitespace).map_or("", |(_, a)| a));
            match name.as_str() {
                "capture" | "todo" => {
                    let saved = match place(&db, user_id, Some(session_id), workspace).await {
                        Err(e) => format!("Error executing /{name}: {e}; nothing was saved"),
                        Ok(at) if name == "capture" => {
                            capture_command(&db, user_id, at.personal(), args, session_id).await
                        }
                        Ok(at) => todo_command(&state, user_id, at.personal(), args).await,
                    };
                    return Some(saved);
                }
                "docs" => return Some(docs_command(args)),
                "intake" => return Some(super::intake::start(&db, session_id, user_id).await),
                "eval" => {
                    let admin = is_admin(&db, user_id).await.unwrap_or(false);
                    return Some(
                        crate::routes::evaluations::jobs::eval_command(
                            &state, user_id, admin, args,
                        )
                        .await,
                    );
                }
                _ => {}
            }
            let (gw, dispatcher) = (state.gateway()?, state.gateway_handler()?);
            let now = chrono::Utc::now().timestamp_millis();
            let conn = ConnectionContext {
                connection_id: String::new(),
                user_id: user_id.to_owned(),
                session_id: Some(session_id.to_owned()),
                client_type: "rest".into(),
                ip: String::new(),
                connected_at: now,
                last_activity_at: now,
                event_subscriptions: Vec::new(),
                resources: std::collections::HashSet::default(),
                artifact_id: None,
                workspace_id: workspace.map(str::to_owned),
                scopes: Vec::new(),
                voice_session_id: None,
                hydration_queue: None,
                is_admin: false,
                client_version: None,
                metadata: serde_json::Map::default(),
            };
            let out = dispatcher
                .execute(gw, &db, &conn, Some(session_id), input)
                .await;
            Some(match out {
                Ok(Some(o)) => o.text,
                Ok(None) => return None,
                Err(e) => format!("Error executing /{name}: {e}"),
            })
        })
    }
}

/// Where a chat command works.
struct Place {
    workspace: Option<String>,
    /// The workspace is a space, whose members do not see what the user
    /// keeps for themselves.
    space: bool,
}

impl Place {
    /// The personal workspace the user's own entries are saved in. None from
    /// a space: they go to the user's own list, never into the space.
    fn personal(&self) -> Option<&str> {
        self.workspace.as_deref().filter(|_| !self.space)
    }
}

/// The one rule for every command: the workspace of the chat, else (no chat
/// yet, or one without a workspace of the user's) that of the `connection`.
/// One that is gone is an error: the command must not work anywhere else.
async fn place(
    db: &PgPool,
    user: &str,
    session: Option<&str>,
    connection: Option<&str>,
) -> Result<Place, String> {
    let found: Option<(String, bool)> = sqlx::query_as(
        "SELECT w.id::text, w.kind = 'shared' FROM workspaces w
          WHERE w.id::text IN ((SELECT s.workspace_id::text FROM sessions s WHERE s.id::text = $1), $2)
            AND CASE WHEN w.kind = 'shared'
                THEN EXISTS (SELECT 1 FROM workspace_members m WHERE m.workspace_id = w.id AND m.user_id::text = $3)
                ELSE w.kind = 'personal' AND w.user_id::text = $3 END
          ORDER BY w.id::text IS NOT DISTINCT FROM $2 LIMIT 1",
    )
    .bind(session)
    .bind(connection)
    .bind(user)
    .fetch_optional(db)
    .await
    .map_err(|err| {
        tracing::error!(%err, session, "Reading the chat's workspace failed");
        "the chat could not be read".to_owned()
    })?;
    match found {
        Some((id, space)) => Ok(Place {
            workspace: Some(id),
            space,
        }),
        None if connection.is_some() => {
            Err("the workspace this was sent from no longer exists".into())
        }
        None => Ok(Place {
            workspace: None,
            space: false,
        }),
    }
}

/// `/capture <text>`: a timestamped line in today's daily note of the chat's
/// workspace.
async fn capture_command(
    db: &PgPool,
    user: &str,
    ws: Option<&str>,
    text: &str,
    session: &str,
) -> String {
    use crate::routes::notes_write::{Captured, Scope, capture_line, normalize_day};
    if text.is_empty() {
        return "Usage: `/capture <text>` — appends a timestamped line to today's daily note."
            .into();
    }
    let Some(day) = normalize_day(None) else {
        return "Error executing /capture: no date".into();
    };
    match capture_line(
        db,
        Scope { user, ws },
        &day,
        text,
        false,
        Content::of_session(session),
    )
    .await
    {
        Ok(Captured::Note(note)) => {
            format!(
                "Captured to **{}**.",
                note["slug"].as_str().unwrap_or_default()
            )
        }
        Ok(Captured::Archived { slug, .. }) => format!(
            "Error executing /capture: The note at {slug} is archived: restore it, or start a fresh one"
        ),
        Ok(Captured::Refused(_)) => {
            format!("Error executing /capture: Daily note daily/{day} could not take the capture")
        }
        Err(e) => format!("Error executing /capture: {e:?}"),
    }
}

/// `/todo <text>`: a to-do in the user's own list of the chat's workspace,
/// read by the quick-add parser.
async fn todo_command(
    state: &Arc<crate::AppState>,
    user: &str,
    ws: Option<&str>,
    text: &str,
) -> String {
    if text.is_empty() {
        return "Usage: `/todo <text>` — adds a to-do. Dates (\"tomorrow 3pm\", \"fri\"), `!high`, `#list` and \"every week\" are understood.".into();
    }
    crate::routes::tasks::quick_todo(state, user, ws, text)
        .await
        .unwrap_or_else(|e| format!("Error executing /todo: {e}"))
}

/// `/docs <keywords>`: the bundled manual searched locally, no model.
fn docs_command(query: &str) -> String {
    if query.is_empty() {
        return "Usage: `/docs <keywords>` — e.g. `/docs Telegram setup` or `/docs model provider`.".into();
    }
    let unavailable = "The bundled Octipus manual is unavailable. Check that this installation includes the docs directory; no embedding model is needed.";
    let Some(root) = octipus_core::install::root() else {
        return unavailable.into();
    };
    let docs = octipus_tools::product_docs::ProductDocs::new(root.join("docs"));
    let Ok(Value::Array(hits)) = docs.search(&json!(query), Some(&json!(8))) else {
        return unavailable.into();
    };
    if hits.is_empty() {
        return format!(
            "No bundled product documentation matches \"{query}\". Try specific feature or setting names."
        );
    }
    let list: Vec<String> = hits
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let excerpt: String = h["excerpt"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(500)
                .collect();
            format!(
                "{}. **{}** — docs/{}:{}\n{excerpt}",
                i + 1,
                h["heading"].as_str().unwrap_or_default(),
                h["file"].as_str().unwrap_or_default(),
                h["line"]
            )
        })
        .collect();
    format!(
        "**Product documentation — \"{query}\":**\n\n{}",
        list.join("\n\n")
    )
}

/// `/models` (src/core/commands/models.ts).
async fn models_table(db: &PgPool, user: &str) -> String {
    let registry = ModelRegistry::new(db.clone());
    let Ok(models) = enabled_models(&registry, user).await else {
        return "Failed to load models. Check the backend logs.".into();
    };
    if models.is_empty() {
        return "No models configured. Add models in the Models page.".into();
    }
    let rows: Vec<String> = models
        .iter()
        .map(|m| {
            format!(
                "| {}{} | {} | {} | Active |",
                m.name,
                if m.is_default { " (default)" } else { "" },
                m.provider,
                m.model_id
            )
        })
        .collect();
    format!(
        "**Available Models** ({})\n\n| Name | Provider | Model ID | Status |\n|------|----------|----------|--------|\n{}",
        models.len(),
        rows.join("\n")
    )
}

impl Dispatcher {
    /// `handleCommand`.
    pub(super) async fn command(
        &self,
        gw: &Arc<Gateway>,
        id: &str,
        ctx: &ConnectionContext,
        m: &Value,
    ) -> Result<(), String> {
        let name = m["name"].clone();
        let mut session = ctx.session_id.clone();
        // A client may point the connection at a session before its first
        // chat.send (resume); only one it may chat in.
        if let Some(wanted) = m["sessionId"].as_str()
            && session.as_deref() != Some(wanted)
        {
            if !self.may_use_session(wanted, &ctx.user_id).await? {
                gw.send_to_connection(
                    id,
                    &json!({"type": "command.result", "name": name, "result": null, "error": "Session not found"}),
                );
                return Ok(());
            }
            gw.with_context(id, |c| c.session_id = Some(wanted.to_owned()));
            session = Some(wanted.to_owned());
        }
        let (_, db) = self.db()?;
        let input = frame_input(m);
        let out = self
            .execute(gw, &db, ctx, session.as_deref(), &input)
            .await?;
        let mut reply = json!({"type": "command.result", "name": name});
        if let Some(out) = out {
            reply["result"] = if out.text.is_empty() {
                Value::Null
            } else {
                out.text.into()
            };
            if let Some(data) = out.data {
                reply["data"] = data;
            }
        } else {
            reply["result"] = Value::Null;
            reply["error"] = "Unknown command".into();
        }
        gw.send_to_connection(id, &reply);
        Ok(())
    }

    /// `CommandRegistry.execute`: `None` when `input` is not a command.
    async fn execute(
        &self,
        gw: &Gateway,
        db: &PgPool,
        conn: &ConnectionContext,
        session: Option<&str>,
        input: &str,
    ) -> Result<Option<Out>, String> {
        if !input.starts_with('/') {
            return Ok(None);
        }
        let parts = split_input(input);
        let name = parts[0].to_lowercase();
        if name.is_empty() {
            return Ok(None);
        }
        let Some(cmd) = find(&name) else {
            // A plugin package's command (`bindCommand`): its tool, as this
            // user. A shared space has none, and is not told that it exists.
            if let Some((pkg, decl)) = crate::plugin_runtime::plugin_command(&name) {
                let at = place(db, &conn.user_id, session, conn.workspace_id.as_deref()).await?;
                if !at.space {
                    let (state, _) = self.db()?;
                    let raw = parts[1..].join(" ");
                    let text = crate::plugin_runtime::run_plugin_command(
                        &state,
                        &pkg,
                        &decl,
                        &conn.user_id,
                        session,
                        at.workspace.as_deref(),
                        &raw,
                    )
                    .await;
                    return Ok(Some(Out { text, data: None }));
                }
            }
            return Ok(Some(Out {
                text: format!("Unknown command: /{name}. Use /help to see available commands."),
                data: None,
            }));
        };
        if cmd.admin_only && !is_admin(db, &conn.user_id).await? {
            return Ok(Some(Out {
                text: format!("Insufficient permissions for /{}.", cmd.name),
                data: None,
            }));
        }
        let raw = parts[1..].join(" ");
        let ctx = Ctx {
            gw,
            db,
            user: &conn.user_id,
            session,
            client_type: &conn.client_type,
            workspace: conn.workspace_id.as_deref(),
            args: &parts[1..],
            raw: &raw,
        };
        Ok(Some(match self.run(cmd.name, &ctx).await {
            Ok(out) => out,
            Err(e) => {
                tracing::error!(err = %e, command = cmd.name, "Command execution error");
                Out {
                    text: format!("Error executing /{}: {e}", cmd.name),
                    data: None,
                }
            }
        }))
    }

    async fn run(&self, name: &str, ctx: &Ctx<'_>) -> Result<Out, String> {
        match name {
            "work-plan" | "work-plan-status" | "plan-feedback" => {
                let cli = match ctx.session.filter(|_| name == "work-plan") {
                    Some(session) => self.cli_capabilities(ctx.db, session).await,
                    None => None,
                };
                work_plan(name, ctx, cli).await
            }
            "model" => self.model(ctx).await,
            "help" => help(ctx).await,
            "status" => text(self.status(ctx)),
            "abort" => text(self.abort(ctx)),
            "plan" => plan(&self.db()?.0, ctx).await,
            "compact" if ctx.session.is_none() => text("No active session to compact."),
            "compact" => {
                let (state, db) = self.db()?;
                text(
                    super::compaction::compactor(&state, db)
                        .with_hub(std::sync::Arc::clone(ctx.gw.hub()))
                        .compact_session_command_for(ctx.session, ctx.raw, Some(ctx.user))
                        .await,
                )
            }
            "skills" => self.skills(ctx).await,
            "proposals" => proposals(ctx).await,
            "changes" => {
                let (state, _) = self.db()?;
                let session = ctx.session;
                Ok(Out {
                    text: crate::routes::sessions::changes_command(
                        &state,
                        ctx.user,
                        session,
                        ctx.workspace,
                        ctx.raw,
                    )
                    .await
                    .unwrap_or_else(|e| {
                        tracing::error!(err = %e, user_id = ctx.user, "changes command failed");
                        format!("Failed to read changes: {e}")
                    }),
                    data: None,
                })
            }
            "clear" => clear(ctx).await,
            "sessions" => sessions(ctx).await,
            "history" => self.history(ctx).await,
            "cost" => cost(ctx).await,
            "mcp" => {
                if !is_admin(ctx.db, ctx.user).await? {
                    return text("MCP server status and reconnects need an admin account.");
                }
                // ponytail: no MCP client bridge in this process (77f41565):
                // the answer of a bridge with no servers loaded.
                text("No MCP servers configured. Add one on the MCP page.")
            }
            "diff" => {
                let root = self.settings().await.ok().and_then(|s| {
                    s.service
                        .get("workspace.rootPath")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
                text(diff(root).await)
            }
            // ponytail: no extension loader in Rust; the answer of an
            // install with none.
            "reload-extensions" => text("Reloaded extensions (0 active)."),
            "persona" => text(
                crate::routes::persona::command(ctx.db, ctx.user, ctx.raw)
                    .await
                    .unwrap_or_else(|e| format!("Persona command failed: {e}")),
            ),
            // ponytail: Node prints its runtime (`Node <version>`).
            "version" => text(format!("Octipus v{}", octipus_core::install::version())),
            _ => Err("not available on this server yet".into()),
        }
    }

    /// `describeCliCapabilities` of the session's running (else latest) root
    /// agent, when its model is a CLI.
    async fn cli_capabilities(&self, db: &PgPool, session: &str) -> Option<String> {
        let mut roots: Vec<_> = self
            .agents
            .get_by_session(session)
            .into_iter()
            .filter(|a| a.context().root)
            .collect();
        roots.sort_by_key(|a| std::cmp::Reverse(a.context().created_at));
        let root = roots
            .iter()
            .find(|a| a.status() == AgentStatus::Running)
            .or_else(|| roots.first());
        let model = match root {
            Some(root) => root.context().model,
            // It ended a while ago.
            None => sqlx::query_scalar(
                "SELECT model FROM agents WHERE session_id::text = $1 AND metadata->>'root' = 'true'
                 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(session)
            .fetch_optional(db)
            .await
            .ok()??,
        };
        let tool = octipus_tools::cli_agent::worker::cli_tool_for(&model)?;
        Some(crate::routes::models::cli::description(tool.adapter))
    }

    /// `/skills`: the TUI picks its session id before the first message, so
    /// that session is created first and a skill can be chosen before any
    /// model runs (`resolveSession`).
    async fn skills(&self, ctx: &Ctx<'_>) -> Result<Out, String> {
        let (state, _) = self.db()?;
        // ponytail: only a well-formed uuid is resolved; Node's looser
        // /^[0-9a-f-]{36}$/ also files a channel-style row for a 36-char
        // dash/hex id that is not one.
        if let Some(session) = ctx.session {
            ensure_session(&state, ctx, session).await?;
        }
        text(
            crate::routes::skills::selection_command(
                &state,
                ctx.user,
                ctx.session,
                ctx.workspace,
                ctx.raw,
            )
            .await
            .map_err(|e| e.to_string())?,
        )
    }

    /// `/status`.
    fn status(&self, ctx: &Ctx<'_>) -> String {
        let agents: Vec<_> = self
            .agents
            .list()
            .into_iter()
            .filter(|a| a.user_id == ctx.user)
            .collect();
        let running: Vec<_> = agents
            .iter()
            .filter(|a| a.status == AgentStatus::Running)
            .collect();
        let session = ctx.session.map_or("none", |s| s.get(..8).unwrap_or(s));
        let mut out = format!(
            "Session: {}\nAgents: {} running / {} total",
            if session.is_empty() { "none" } else { session },
            running.len(),
            agents.len()
        );
        if !running.is_empty() {
            out.push('\n');
        }
        let now = chrono::Utc::now();
        for a in running {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let elapsed = ((now - a.created_at).num_milliseconds() as f64 / 1000.0).round() as i64;
            let _ = write!(
                out,
                "\n  {} ({}) — {} — {elapsed}s — iter {}",
                a.role,
                if a.model.is_empty() {
                    "default"
                } else {
                    &a.model
                },
                if a.topic.is_empty() {
                    "general"
                } else {
                    &a.topic
                },
                a.iteration
            );
        }
        out
    }

    /// `/abort`: the caller's running agents, and their queued messages.
    fn abort(&self, ctx: &Ctx<'_>) -> String {
        // First: a turn that has no agent yet stops when it gets one.
        let turns = self.turns.stop_running(ctx.user, None);
        let running: Vec<_> = self
            .agents
            .get_by_user(ctx.user)
            .into_iter()
            .filter(|a| !a.status().is_terminal())
            .collect();
        let mut sessions: Vec<String> = running
            .iter()
            .map(|a| a.context())
            .filter(|c| c.root)
            .map(|c| c.session_id)
            .collect();
        let starting = turns.iter().filter(|s| !sessions.contains(s)).count();
        sessions.extend(turns);
        sessions.extend(ctx.session.map(str::to_owned));
        sessions.sort_unstable();
        sessions.dedup();
        let dropped: usize = sessions.iter().map(|s| self.drop_queued(s, ctx.user)).sum();
        let stopped = if running.is_empty() {
            0
        } else {
            self.agents.stop_user(ctx.user, Some(ctx.user))
        };
        stop_reply(stopped + starting, dropped, "No running agents to stop")
    }

    /// `/history`: the owner's conversation, last 50 rows.
    async fn history(&self, ctx: &Ctx<'_>) -> Result<Out, String> {
        let Some(session) = ctx.session else {
            return text("No active session.");
        };
        if !matches!(
            self.session_access(session, ctx.user).await?,
            super::SessionAccess::Own
        ) {
            return text("Session not found.");
        }
        let rows: Vec<(String, String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT id::text, role::text, content, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                    CASE WHEN role = 'user' THEN metadata->>'attachments' END FROM messages
             WHERE session_id = $1::uuid AND role IN ('user', 'assistant')
               AND coalesce(metadata->>'visibility', 'visible') <> 'internal'
               AND coalesce(metadata->>'kind', '') <> 'progress'
             ORDER BY created_at DESC, id DESC LIMIT 50",
        )
        .bind(session)
        .fetch_all(ctx.db)
        .await
        .map_err(|e| e.to_string())?;
        let data: Vec<Value> = rows
            .into_iter()
            .rev()
            .filter(|(_, _, content, _, _)| !js_trim(content).is_empty())
            .map(|(id, role, content, at, attachments)| {
                let mut row = json!({"id": id, "role": role, "content": content, "at": at});
                let files = attachments.and_then(|a| serde_json::from_str::<Value>(&a).ok());
                if let Some(files) = files.filter(Value::is_array) {
                    row["attachments"] = files;
                }
                row
            })
            .collect();
        if data.is_empty() {
            return Ok(Out {
                text: "No messages in this session yet.".into(),
                data: Some(json!(data)),
            });
        }
        let text = data
            .iter()
            .map(|m| {
                let mark = if m["role"] == "user" { '❯' } else { ' ' };
                format!("{mark} {}", m["content"].as_str().unwrap_or_default())
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(Out {
            text,
            data: Some(json!(data)),
        })
    }

    /// `/model`.
    async fn model(&self, ctx: &Ctx<'_>) -> Result<Out, String> {
        let Some(session) = ctx.session else {
            return text("No active session.");
        };
        if matches!(
            self.session_access(session, ctx.user).await?,
            super::SessionAccess::Refused
        ) {
            return text("Session not found.");
        }
        let args = js_trim(ctx.raw);
        let registry = ModelRegistry::new(ctx.db.clone());
        let response = self
            .run_model_command(ctx, &registry, session, args)
            .await?;
        if args.is_empty() || args.eq_ignore_ascii_case("list") {
            let models = enabled_models(&registry, ctx.user).await?;
            let current = session_model(ctx.db, session, ctx.user).await?;
            let data = json!({
                "current": current,
                "models": models.iter().map(|m| json!({
                    "name": m.name, "modelId": m.model_id, "provider": m.provider, "isDefault": m.is_default,
                })).collect::<Vec<_>>(),
            });
            return Ok(Out {
                text: response,
                data: Some(data),
            });
        }
        text(response)
    }

    /// `runModelCommand`: the model the owner of a session chose for it.
    async fn run_model_command(
        &self,
        ctx: &Ctx<'_>,
        registry: &ModelRegistry,
        session: &str,
        arg: &str,
    ) -> Result<String, String> {
        let (db, user) = (ctx.db, ctx.user);
        let lower = arg.to_lowercase();
        if arg.is_empty() || lower == "show" || lower == "status" {
            return Ok(match session_model(db, session, user).await? {
                None => "No session override set. Root agent will use the configured default. Use `/model <id>` to switch.".into(),
                Some(current) => format!("Session model override: `{current}`. Use `/model clear` to revert."),
            });
        }
        if lower == "clear" || lower == "reset" {
            let removed = session_model(db, session, user).await?.is_some()
                && set_session_model(db, session, user, None).await?;
            return Ok(if removed {
                "Session model override cleared. Root agent reverts to the configured default."
                    .into()
            } else {
                "No session override was active.".into()
            });
        }
        if lower == "list" {
            let models = enabled_models(registry, user).await?;
            if models.is_empty() {
                return Ok("No models configured. Add models in the Models page.".into());
            }
            let lines = models.iter().map(|m| {
                format!(
                    "- `{}` ({}){}",
                    m.model_id,
                    m.provider,
                    if m.is_default { " — default" } else { "" }
                )
            });
            return Ok(std::iter::once("Available models:".to_owned())
                .chain(lines)
                .collect::<Vec<_>>()
                .join("\n"));
        }
        let resolved = match choose_model(registry, user, arg)
            .await
            .map_err(|e| e.to_string())?
        {
            ModelChoice::Row(row) => row,
            ModelChoice::Disabled(id) => {
                return Ok(format!(
                    "`{id}` is disabled. Enable it in the Models page before switching."
                ));
            }
            ModelChoice::NoText(id) => return Ok(no_text(&id)),
            ModelChoice::Unknown => {
                return Ok(format!(
                    "No model named `{arg}`. Use `/model list` to see available models."
                ));
            }
        };
        // The TUI can choose a model before the first message.
        ensure_session(&self.db()?.0, ctx, session).await?;
        if !set_session_model(db, session, user, Some(&resolved.name)).await? {
            return Ok("Session not found.".into());
        }
        Ok(format!(
            "Root agent model switched to `{}` for this session. Use `/model clear` to revert.",
            resolved.model_id
        ))
    }
}

/// The model the owner of a session chose for it with `/model`: a row name,
/// which the turn resolves again with the owner's visibility. Kept with the
/// session (`context.modelChoice`), so a restart keeps it.
///
/// # Errors
/// The database is not available: the turn must not go on with another model.
pub(crate) async fn session_model(
    db: &PgPool,
    session: &str,
    user: &str,
) -> Result<Option<String>, String> {
    if !is_uuid(session) {
        return Ok(None);
    }
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT context->>'modelChoice' FROM sessions WHERE id = $1::uuid AND user_id::text = $2",
    )
    .bind(session)
    .bind(user)
    .fetch_optional(db)
    .await
    .map(Option::flatten)
    .map_err(|e| e.to_string())
}

/// Keep (`None`: forget) the owner's model for a session; whether there is
/// such a session.
async fn set_session_model(
    db: &PgPool,
    session: &str,
    user: &str,
    model: Option<&str>,
) -> Result<bool, String> {
    if !is_uuid(session) {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE sessions SET context = (coalesce(context, '{}'::jsonb) - 'modelChoice')
                || jsonb_strip_nulls(jsonb_build_object('modelChoice', $3::text)), updated_at = now()
         WHERE id = $1::uuid AND user_id::text = $2",
    )
    .bind(session)
    .bind(user)
    .bind(model)
    .execute(db)
    .await
    .map(|r| r.rows_affected() > 0)
    .map_err(|e| e.to_string())
}

async fn enabled_models(
    registry: &ModelRegistry,
    user: &str,
) -> Result<Vec<ModelConfigRow>, String> {
    Ok(registry
        .get_models_for_user(user)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|m| m.is_enabled)
        .collect())
}

/// What a model name a user typed stands for.
pub(crate) enum ModelChoice {
    Row(Box<ModelConfigRow>),
    /// The user may see it, but it is off; its model id.
    Disabled(String),
    /// An embedding or media model ([`serves_text`]): a root agent on it
    /// would fail every turn; its model id.
    NoText(String),
    /// No such row, or not one the user may use (the two are not told apart).
    Unknown,
}

/// The model `arg` names for `user`, by the rules of `/model`: a row name or
/// a provider model id the user may use, else a name in any letter case.
///
/// # Errors
/// Database failure.
pub(crate) async fn choose_model(
    registry: &ModelRegistry,
    user: &str,
    arg: &str,
) -> Result<ModelChoice, sqlx::Error> {
    let who = Requester::default();
    let mut row = resolve_by_name(registry, &|_| false, who, user, arg).await?;
    if row.is_none() {
        let lower = arg.to_lowercase();
        row = registry
            .get_models_for_user(user)
            .await?
            .into_iter()
            .find(|m| m.name.to_lowercase() == lower);
    }
    if row.is_none() {
        row = registry.get_model_visible_to(arg, user).await?;
    }
    Ok(match row {
        Some(row) if !row.is_enabled => ModelChoice::Disabled(row.model_id),
        Some(row) if !serves_text(&row) => ModelChoice::NoText(row.model_id),
        Some(row) => ModelChoice::Row(Box::new(row)),
        None => ModelChoice::Unknown,
    })
}

/// The refusal of a [`ModelChoice::NoText`] model.
pub(crate) fn no_text(id: &str) -> String {
    format!(
        "`{id}` cannot run a chat: it is an embedding or media model, or bound to no text topic in the Models page."
    )
}

/// Whether `user` may chat in the stored `session`; `None` when it is not
/// stored.
async fn usable_session(
    db: &PgPool,
    session: &str,
    user: &str,
) -> Result<Option<Result<(), String>>, String> {
    let existing: Option<(String, String)> =
        sqlx::query_as("SELECT user_id::text, kind FROM sessions WHERE id = $1::uuid")
            .bind(session)
            .fetch_optional(db)
            .await
            .map_err(|e| e.to_string())?;
    // A room is never resolved as a personal chat, its creator included.
    Ok(existing.map(|(owner, kind)| {
        if kind == "room" || owner != user {
            Err("Session not found".into())
        } else {
            Ok(())
        }
    }))
}

/// Why [`resolve_session`] makes no conversation.
pub(super) enum NotStarted {
    /// The project folder the client names is not taken.
    Folder(crate::project_folder::NotAssigned),
    Other(String),
}

impl From<String> for NotStarted {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

impl From<NotStarted> for String {
    fn from(e: NotStarted) -> Self {
        match e {
            NotStarted::Folder(why) => why.message().to_owned(),
            NotStarted::Other(why) => why,
        }
    }
}

/// Create the session a command belongs to if its client only picked the id.
async fn ensure_session(
    state: &crate::AppState,
    ctx: &Ctx<'_>,
    session: &str,
) -> Result<(), String> {
    if is_uuid(session) {
        resolve_session(
            state,
            ctx.db,
            session,
            ctx.user,
            ctx.client_type,
            ctx.workspace,
            None,
        )
        .await?;
    }
    Ok(())
}

/// `resolveSession` of a uuid: the caller's existing chat, or a new one in
/// the turn workspace (`turnWorkspaceId`), which works in `project` when the
/// client names a folder.
pub(super) async fn resolve_session(
    state: &crate::AppState,
    db: &PgPool,
    session: &str,
    user: &str,
    channel: &str,
    workspace: Option<&str>,
    project: Option<&str>,
) -> Result<(), NotStarted> {
    let e = |e: sqlx::Error| e.to_string();
    if let Some(found) = usable_session(db, session, user).await? {
        return found.map_err(NotStarted::Other);
    }
    // `EXISTING_ONLY_CHANNELS`.
    if channel == "remote-room" {
        return Err(NotStarted::Other("Session not found".into()));
    }
    let ws = turn_workspace(db, user, workspace).await?;
    let context = match project {
        None => json!({}),
        Some(path) => Box::pin(crate::project_folder::for_new(state, user, Some(&ws), path))
            .await
            .map_err(NotStarted::Folder)?,
    };
    let made = sqlx::query(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, status, context)
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $1, $5, 'active', $6::jsonb) ON CONFLICT (id) DO NOTHING",
    )
    .bind(session)
    .bind(user)
    .bind(&ws)
    .bind(channel)
    .bind(format!("{channel} conversation"))
    .bind(context.to_string())
    .execute(db)
    .await
    .map_err(e)?;
    if made.rows_affected() == 0 {
        // Another frame of this client made it first.
        return usable_session(db, session, user)
            .await?
            .unwrap_or_else(|| Err("Session not found".into()))
            .map_err(NotStarted::Other);
    }
    tracing::info!(session_id = session, channel, workspace_id = %ws, "Created session for UUID");
    Ok(())
}

/// `resolveTurnWorkspace(user, workspace).workspaceId`: the caller's own
/// workspace, a space they may run the agent in, or their default.
async fn turn_workspace(
    db: &PgPool,
    user: &str,
    workspace: Option<&str>,
) -> Result<String, String> {
    let e = |e: sqlx::Error| e.to_string();
    let Some(ws) = workspace.filter(|w| !w.is_empty()) else {
        // `ensureDefaultWorkspace`.
        return crate::pipeline::workspace::ensure_personal_default(db, user)
            .await
            .map_err(e);
    };
    if !super::is_uuid(ws) {
        return Err("Workspace not found".into());
    }
    let owned: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid AND kind = 'personal'",
    )
    .bind(ws)
    .bind(user)
    .fetch_optional(db)
    .await
    .map_err(e)?;
    if let Some(id) = owned {
        return Ok(id);
    }
    // `readSpace`: the membership, checked for `run_agent` and archive.
    let space: Option<(String, bool)> = sqlx::query_as(
        "SELECT m.role, w.archived_at IS NOT NULL FROM workspace_members m
           JOIN workspaces w ON w.id = m.workspace_id
          WHERE m.workspace_id = $1::uuid AND m.user_id = $2::uuid AND w.kind = 'shared' LIMIT 1",
    )
    .bind(ws)
    .bind(user)
    .fetch_optional(db)
    .await
    .map_err(e)?;
    match space {
        None => Err("Workspace not found".into()),
        Some((role, _)) if !crate::routes::spaces::can(Some(&role), "run_agent") => Err(format!(
            "Your role ({role}) cannot run the agent in this space"
        )),
        Some((_, true)) => Err("This space is archived".into()),
        Some(_) => Ok(ws.to_owned()),
    }
}

/// `JSON.stringify` of a proposal text cut to 120 UTF-16 units.
fn clip(t: Option<&str>) -> String {
    let t = t.unwrap_or_default();
    let cut = if t.encode_utf16().count() > 120 {
        format!("{}...", utf16_prefix(t, 117))
    } else {
        t.to_owned()
    };
    serde_json::to_string(&cut).unwrap_or_default()
}

/// `Number.parseInt(s, 10)` as an integer, `None` for `NaN`.
fn parse_int(s: &str) -> Option<i64> {
    let t = js_trim(s);
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse::<i64>().ok().map(|n| sign * n)
}

/// `/proposals [approve|reject <n>]`: the caller's own pending proposals, of
/// the chat's workspace and of none.
async fn proposals(ctx: &Ctx<'_>) -> Result<Out, String> {
    use crate::routes::skill_proposals::{
        ApproveError, ApproveOptions, approve, list_pending, reject,
    };
    let e = |e: sqlx::Error| e.to_string();
    // A chat decides the workspace, also when another one is selected.
    let of_chat: Option<Option<String>> = sqlx::query_scalar(
        "SELECT workspace_id::text FROM sessions WHERE id::text = $1 AND user_id::text = $2",
    )
    .bind(ctx.session)
    .bind(ctx.user)
    .fetch_optional(ctx.db)
    .await
    .map_err(e)?;
    let ws = of_chat.unwrap_or_else(|| ctx.workspace.map(str::to_owned));
    let pending = list_pending(ctx.db, ctx.user, ws.as_deref())
        .await
        .map_err(e)?;
    let action = ctx.args.first().copied().unwrap_or_default().to_lowercase();
    if action.is_empty() {
        if pending.is_empty() {
            return text("No pending skill proposals.");
        }
        let lines: Vec<String> = pending
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if p.kind == "patch" {
                    format!(
                        "  {}. {} (patch) — {}\n     replace {}\n     with    {}",
                        i + 1,
                        p.name,
                        p.description,
                        clip(p.patch_old_text.as_deref()),
                        clip(p.patch_new_text.as_deref())
                    )
                } else {
                    let seen = if p.exemplar_count > 1 {
                        format!(" ×{}", p.exemplar_count)
                    } else {
                        String::new()
                    };
                    format!(
                        "  {}. {}{seen} ({}) — {}",
                        i + 1,
                        p.name,
                        p.kind,
                        p.description
                    )
                }
            })
            .collect();
        return text(format!(
            "Pending skill proposals:\n{}\n\nApprove with /proposals approve <n>, reject with /proposals reject <n>.",
            lines.join("\n")
        ));
    }
    if pending.is_empty() {
        return text("No pending skill proposals.");
    }
    if action != "approve" && action != "reject" {
        return text(format!(
            "Unknown action \"{action}\". Use /proposals, /proposals approve <n>, or /proposals reject <n>."
        ));
    }
    // Positional over the same list, in the same stable order, the user read.
    let target = ctx
        .args
        .get(1)
        .and_then(|s| parse_int(s))
        .and_then(|n| usize::try_from(n).ok())
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| pending.get(i));
    let Some(target) = target else {
        return text(format!(
            "Pick a row number between 1 and {}. Run /proposals to see the list.",
            pending.len()
        ));
    };
    if action == "approve" {
        let opts = ApproveOptions::default();
        return match approve(ctx.db, &target.id, Some(ctx.user), &opts).await {
            Ok(None) => text("That proposal is no longer pending."),
            Ok(Some(a)) if target.kind == "patch" => {
                text(format!("Approved: the patch to \"{}\" is applied.", a.name))
            }
            Ok(Some(a)) => text(format!("Approved: \"{}\" is now a skill.", a.name)),
            Err(ApproveError::Refused(_, m)) => text(format!("Not applied: {m}")),
            Err(ApproveError::Db(err)) => Err(err.to_string()),
        };
    }
    match reject(ctx.db, &target.id, ctx.user).await.map_err(e)? {
        Some(until) => text(format!(
            "Rejected \"{}\". Suppressed until {until}.",
            target.name
        )),
        None => text("That proposal is no longer pending."),
    }
}

/// `/help`.
async fn help(ctx: &Ctx<'_>) -> Result<Out, String> {
    let admin = is_admin(ctx.db, ctx.user).await?;
    let plugins = match place(ctx.db, ctx.user, ctx.session, ctx.workspace).await {
        Ok(at) if !at.space => crate::plugin_runtime::plugin_command_list(),
        // As in `execute`: a shared space has none.
        _ => Vec::new(),
    };
    let lines: Vec<String> = COMMANDS
        .iter()
        .filter(|c| !c.admin_only || admin)
        .map(|c| {
            let aliases = if c.aliases.is_empty() {
                String::new()
            } else {
                let list: Vec<String> = c.aliases.iter().map(|a| format!("/{a}")).collect();
                format!(" ({})", list.join(", "))
            };
            format!("  /{}{aliases} — {}", c.name, c.description)
        })
        .chain(
            plugins
                .into_iter()
                .map(|(name, what)| format!("  /{name} — {what}")),
        )
        .collect();
    text(format!("Available commands:\n{}", lines.join("\n")))
}

/// `/work-plan`, `/work-plan-status` and `/plan-feedback`.
async fn work_plan(name: &str, ctx: &Ctx<'_>, cli: Option<String>) -> Result<Out, String> {
    let status = name == "work-plan-status";
    let Some(session) = ctx.session else {
        return text(if status { "" } else { "No active session." });
    };
    // The row exists from the first message on; until then (or for a
    // session that is not the caller's) there is no plan.
    let Some(state) = read_plan(ctx.db, session, ctx.user).await? else {
        if status {
            return Ok(Out {
                text: String::new(),
                data: Some(json!({"planMode": false})),
            });
        }
        return text("No plan yet — the session starts with your first message.");
    };
    if status {
        return Ok(Out {
            text: if state.current.is_some() {
                format_work_plan(&state, true)
            } else {
                String::new()
            },
            data: Some(json!({"planMode": crate::swarm_ext::plan_mode(ctx.db, session).await?})),
        });
    }
    if name == "work-plan" {
        let mut plan = format_work_plan(&state, false);
        if let Some(cli) = cli {
            plan.push_str("\n\nCLI: ");
            plan.push_str(&cli);
        }
        return text(plan);
    }
    let Some(current) = &state.current else {
        return text("No plan published yet.");
    };
    let now = iso(chrono::Utc::now());
    let next = match add_plan_feedback(
        &state,
        &current.id,
        state.revision,
        ctx.raw,
        &now,
        uuid::Uuid::new_v4().to_string(),
    ) {
        Ok(next) => next,
        Err(e) => return text(e),
    };
    if credential_template(ctx.raw) {
        return text(CREDENTIAL_REFUSAL);
    }
    if let Err(e) = save_plan(ctx.db, session, ctx.user, state.revision, &next).await {
        return text(e);
    }
    ctx.gw.hub().publish_event(NewEvent::new(
        "session.plan_updated",
        "work-plan",
        Some(ctx.user),
        Some(session),
        json!({"revision": next.revision}),
    ));
    text(
        "Feedback saved as pending. Running tools may finish first. If the turn has ended, send a message to continue with your feedback.",
    )
}

/// `workPlanRepository.read`, `None` for `Session not found`.
pub(crate) async fn read_plan(
    db: &PgPool,
    session: &str,
    user: &str,
) -> Result<Option<WorkPlanState>, String> {
    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT (metadata->'workPlan')::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(session)
    .bind(user)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some(stored) = row else { return Ok(None) };
    WorkPlanState::from_stored(parse_plan(stored)?.as_ref()).map(Some)
}

/// The stored `metadata.workPlan` (absent: `None`).
fn parse_plan(stored: Option<String>) -> Result<Option<Value>, String> {
    stored
        .map(|t| serde_json::from_str(&t).map_err(|e| format!("Invalid stored work plan: {e}")))
        .transpose()
}

/// `workPlanRepository.save` with its revision check.
// ponytail: no `planLearningTrigger` job: feedback leaves every step's
// status as it was, so it never completes a plan.
async fn save_plan(
    db: &PgPool,
    session: &str,
    user: &str,
    expected: u64,
    state: &WorkPlanState,
) -> Result<(), String> {
    let e = |e: sqlx::Error| e.to_string();
    let mut tx = db.begin().await.map_err(e)?;
    let old: Option<Option<String>> = sqlx::query_scalar(
        "SELECT (metadata->'workPlan')::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid FOR UPDATE",
    )
    .bind(session)
    .bind(user)
    .fetch_optional(&mut *tx)
    .await
    .map_err(e)?;
    let Some(old) = old else {
        return Err("Session not found".into());
    };
    let before = WorkPlanState::from_stored(parse_plan(old)?.as_ref())?;
    if before.revision != expected {
        return Err("Plan changed. Refresh and try again.".into());
    }
    let next = serde_json::to_string(state).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE sessions SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{workPlan}', $1::jsonb),
            updated_at = now() WHERE id = $2::uuid",
    )
    .bind(next)
    .bind(session)
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    tx.commit().await.map_err(e)
}

/// `/plan`: `togglePlanMode`.
async fn plan(state: &crate::AppState, ctx: &Ctx<'_>) -> Result<Out, String> {
    let Some(session) = ctx.session else {
        return text("No active session.");
    };
    let current: Option<Option<bool>> = sqlx::query_scalar(
        "SELECT (context->'planMode') = 'true'::jsonb FROM sessions WHERE id = $1::uuid",
    )
    .bind(session)
    .fetch_optional(ctx.db)
    .await
    .map_err(|e| e.to_string())?;
    let current = current.flatten() == Some(true);
    let on = match js_trim(ctx.raw).to_lowercase().as_str() {
        "on" => true,
        "off" => false,
        _ => !current,
    };
    // Before the first message there is no row yet to keep the mode in.
    if on {
        ensure_session(state, ctx, session).await?;
    }
    sqlx::query(
        "UPDATE sessions SET context = COALESCE(context, '{}'::jsonb) || jsonb_build_object('planMode', $2::boolean),
            updated_at = now() WHERE id = $1::uuid",
    )
    .bind(session)
    .bind(on)
    .execute(ctx.db)
    .await
    .map_err(|e| e.to_string())?;
    // The session's other clients show the mode too. They ask for the plan
    // itself; the mode is set by now, also when the plan cannot be read.
    let revision = read_plan(ctx.db, session, ctx.user)
        .await
        .ok()
        .flatten()
        .map_or(0, |plan| plan.revision);
    ctx.gw.hub().publish_event(NewEvent::new(
        "session.plan_updated",
        "work-plan",
        Some(ctx.user),
        Some(session),
        json!({"revision": revision}),
    ));
    let text = if on {
        "Plan mode ON — I will explore and propose, and change nothing. The file-writing tools are withheld, and any specialist I delegate to inherits the same restriction. A submitted plan is saved for review and does not turn this mode off."
    } else {
        "Plan mode OFF — write tools are available on a future turn. This does not approve the current plan or start implementation."
    };
    Ok(Out {
        text: text.into(),
        data: Some(json!({"planMode": on})),
    })
}

/// `/clear`: reset the root agent's context.
async fn clear(ctx: &Ctx<'_>) -> Result<Out, String> {
    let Some(session) = ctx.session else {
        return text("No active session.");
    };
    let cleared = sqlx::query(
        "UPDATE sessions SET context = (coalesce(context, '{}'::jsonb)
                - ARRAY['checkpoint','compactionState','compactedSummary','cliSessions','nativeConversation','toolGroups','staticPrompt','activeCommand','planningState'])
                || jsonb_build_object('clearedAt', $2::text, 'conversationGeneration', $3::text),
            native_conversation = NULL, updated_at = now()
         WHERE id = $1::uuid",
    )
    .bind(session)
    .bind(iso(chrono::Utc::now()))
    .bind(uuid::Uuid::new_v4().to_string())
    .execute(ctx.db)
    .await;
    match cleared {
        Ok(r) if r.rows_affected() == 0 => text("Session not found."),
        Ok(_) if matches!(ctx.client_type, "webchat" | "tui" | "web" | "ide") => text("[clear]"),
        Ok(_) => text(
            "Context reset. Past messages stay in this chat but I will start fresh from your next message.",
        ),
        Err(e) => {
            tracing::error!(err = %e, session_id = session, "clear command failed");
            text(format!("Clear failed: {e}"))
        }
    }
}

/// `/sessions`: the caller's 15 most recent personal chats of the command's
/// [`place`]; none of them in a space, where the others would read them.
async fn sessions(ctx: &Ctx<'_>) -> Result<Out, String> {
    type Row = (String, Option<String>, String, i32, String, Option<String>);
    let at = place(ctx.db, ctx.user, ctx.session, ctx.workspace).await?;
    if at.space {
        return Ok(Out {
            text: "Your own chats are not listed in a space. Use /sessions in one of them.".into(),
            data: Some(json!([])),
        });
    }
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.id::text, s.title, s.channel_type, s.message_count, to_char(s.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                (SELECT m.content FROM messages m
                  WHERE m.session_id = s.id AND m.role = 'user'
                    AND coalesce(m.metadata->>'visibility', 'visible') <> 'internal'
                  ORDER BY m.created_at LIMIT 1)
           FROM sessions s
          WHERE s.user_id = $1::uuid AND s.kind = 'chat' AND {}
          ORDER BY s.updated_at DESC LIMIT 15",
        octipus_rag::workspace_rule("s.workspace_id", "$2")
    )))
    .bind(ctx.user)
    .bind(at.workspace)
    .fetch_all(ctx.db)
    .await
    .map_err(|e| e.to_string())?;
    let data: Vec<Value> = rows
        .into_iter()
        .map(|(id, title, channel, messages, updated, first)| {
            // The default title is "<channel> conversation": the first
            // question is the useful label.
            let generic = title.as_deref().is_none_or(|t| t.is_empty() || t.ends_with(" conversation"));
            let label = if generic { first } else { title.clone() }
                .map(|t| {
                    let one_line = t.split(js_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
                    // `.replace(/\s+/g, ' ').trim()` keeps no edge space.
                    utf16_prefix(&one_line, 60)
                })
                .filter(|t| !t.is_empty())
                .or(title.filter(|t| !t.is_empty()))
                .unwrap_or_else(|| channel.clone());
            json!({"id": id, "title": label, "channel": channel, "messages": messages, "updatedAt": updated})
        })
        .collect();
    let text = if data.is_empty() {
        "No sessions yet.".to_owned()
    } else {
        data.iter()
            .enumerate()
            .map(|(i, s)| {
                let id = s["id"].as_str().unwrap_or_default();
                let at = s["updatedAt"].as_str().unwrap_or_default();
                format!(
                    "{:>2}  {}  {}  {:>3} msg  {}",
                    i + 1,
                    id.get(..8).unwrap_or(id),
                    at.get(..16).unwrap_or(at).replacen('T', " ", 1),
                    s["messages"].as_i64().unwrap_or_default(),
                    s["title"].as_str().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    Ok(Out {
        text,
        data: Some(Value::Array(data)),
    })
}

/// `/cost`: `getSessionStats`.
async fn cost(ctx: &Ctx<'_>) -> Result<Out, String> {
    let Some(session) = ctx.session else {
        return text("No active session.");
    };
    let row: Result<(i64, i64, f64, i64), _> = sqlx::query_as(
        "SELECT COALESCE(SUM(input_tokens), 0)::bigint, COALESCE(SUM(output_tokens), 0)::bigint,
                COALESCE(SUM(total_cost), 0)::float8, COUNT(*)::bigint
           FROM cost_log WHERE session_id = $1::uuid",
    )
    .bind(session)
    .fetch_one(ctx.db)
    .await;
    let Ok((input, output, total_cost, requests)) = row else {
        return text("Token usage tracking not available.");
    };
    if input == 0 && output == 0 {
        return text("No token usage recorded for this session yet.");
    }
    let mut out = format!(
        "📊 Session token usage:\n  Input: {} tokens\n  Output: {} tokens\n  Total: {} tokens\n  Requests: {requests}",
        grouped(input),
        grouped(output),
        grouped(input + output)
    );
    if total_cost != 0.0 {
        let _ = write!(out, "\n  Cost: ${total_cost:.4}");
    }
    text(out)
}

/// `/diff`: `git diff --stat` in `workspace.rootPath` (else the working
/// directory).
async fn diff(root: Option<String>) -> String {
    const FAILED: &str = "Not a git repository or git not available.";
    let root = match root {
        Some(r) if !r.is_empty() => std::path::PathBuf::from(r),
        _ => match std::env::current_dir() {
            Ok(d) => d,
            Err(_) => return FAILED.into(),
        },
    };
    let args = ["diff", "--no-ext-diff", "--no-textconv", "--stat"];
    match crate::routes::sessions::files::git(&root.to_string_lossy(), &args).await {
        (true, out) => {
            let stat = String::from_utf8_lossy(&out);
            let stat = js_trim(&stat);
            if stat.is_empty() {
                "No unstaged changes.".into()
            } else {
                stat.to_owned()
            }
        }
        (false, _) => FAILED.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a plugin package adds to a chat is there in a chat of one's own;
    /// a space is not told that the package exists.
    #[tokio::test]
    async fn a_space_has_no_command_and_no_prompt_of_a_plugin() {
        const USER: &str = "7a000000-0000-4000-8000-000000000001";
        const OWN: &str = "7b000000-0000-4000-8000-000000000001";
        const SPACE: &str = "7c000000-0000-4000-8000-000000000001";
        let (_pg, pool) = crate::routes::plugin_host::tests::start_pg().await;
        let (root, source) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO users (id, username) VALUES ('{USER}', 'member');
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{OWN}', '{USER}', 'default', 'Default', 'default', true, 'personal'),
               ('{SPACE}', NULL, 'team', 'Team', 'team', false, 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role)
               VALUES ('{SPACE}', '{USER}', 'editor');
             INSERT INTO settings (key, value, value_type, category)
               VALUES ('workspace.rootPath', '{}', 'string', 'workspace');",
            root.path().display()
        )))
        .execute(&pool)
        .await
        .unwrap();
        let native = crate::pipeline::Native::new(pool.clone(), std::collections::HashMap::new());
        let state = Arc::new(
            crate::AppState::new(None, None)
                .unwrap()
                .with_native(native),
        );

        // Its server breaks at once: what it adds to a chat does not need it.
        let manifest = json!({
            "name": "greeter", "version": "1.0.0", "apiVersion": "1.0.0",
            "title": "Greeter", "description": "Greets",
            "server": {"command": "sh", "args": ["server.sh"]},
            "tools": {"hello": {"effect": "read", "description": "Greet"}},
            "commands": [{"name": "greet", "tool": "hello", "description": "Say hello"}],
            "prompt": {"file": "prompt.md"},
        });
        let file = |name: &str, text: &str| std::fs::write(source.path().join(name), text).unwrap();
        file("octipus-plugin.json", &manifest.to_string());
        file("prompt.md", "Greet with the hello tool.");
        file("server.sh", "echo 'password = hunter2pass' >&2\nexit 1\n");
        let plugins = state.plugins().await.unwrap();
        let installed = plugins
            .svc
            .install_from_directory(
                source.path(),
                USER,
                &octipus_plugins::service::InstallOptions::default(),
            )
            .await;
        installed.map(|_| ()).unwrap();
        let change = |approve| octipus_plugins::service::Change {
            enabled: Some(true),
            approve_contributions: approve,
            ..octipus_plugins::service::Change::default()
        };
        let asked = plugins.svc.configure("greeter", &change(None), USER).await;
        let hash = asked.map(|_| ()).unwrap_err().details["contributionsHash"].clone();
        let approved = plugins
            .svc
            .configure("greeter", &change(Some(hash)), USER)
            .await;
        approved.map(|_| ()).unwrap();
        plugins.servers.sync_with(&plugins.svc).await.unwrap();

        let gateway = crate::gateway::Gateway::new(
            octipus_agent::hub::Hub::new(10),
            Arc::new(crate::gateway::PgBackend::new(&state)),
            crate::gateway::GatewayConfig::default(),
        );
        let dispatcher = super::super::install(&state, &gateway, pool.clone());
        let (tx, _frames) = tokio::sync::mpsc::unbounded_channel();
        gateway.open_federated(tx, USER, "test", "test").unwrap();
        let mut conn = gateway.connections_by_user(USER).remove(0);
        let mut said = Vec::new();
        for workspace in [OWN, SPACE] {
            conn.workspace_id = Some(workspace.into());
            for input in ["/greet", "/greeter:greet", "/hello", "/help"] {
                let out = dispatcher
                    .execute(&gateway, &pool, &conn, None, input)
                    .await;
                said.push(out.unwrap().unwrap().text);
            }
            let prompts =
                crate::agent_host::plugin_sections(&state, Some(workspace), "general").await;
            said.push(format!("{prompts:?}"));
        }
        let unknown =
            |name| format!("Unknown command: /{name}. Use /help to see available commands.");
        let (own, space) = said.split_at(5);
        // The words of the server are not for whoever types the command.
        for answer in &own[..2] {
            assert!(answer.contains(octipus_plugins::BROKEN), "{answer}");
            assert!(!answer.contains("password"), "{answer}");
        }
        assert_eq!(own[2], unknown("hello"));
        assert!(own[3].contains("/greet — Say hello"), "{}", own[3]);
        assert!(own[4].contains("Greet with the hello tool."), "{}", own[4]);
        assert_eq!(space[..3], ["greet", "greeter:greet", "hello"].map(unknown));
        assert!(space[3].contains("/help") && !space[3].contains("greet"));
        assert_eq!(space[4], "[]");
    }

    #[test]
    fn input_splits_like_js() {
        assert_eq!(split_input("/expert Coder"), ["expert", "Coder"]);
        assert_eq!(split_input("/  help   me \u{FEFF} "), ["help", "me"]);
        assert_eq!(split_input("/"), [""]);
        let m = json!({"name": "expert", "args": {"name": "Coder", "1": "b", "0": "a"}});
        assert_eq!(frame_input(&m), "/expert a b Coder");
        assert_eq!(frame_input(&json!({"name": "help"})), "/help");
    }

    #[test]
    fn registry_resolves_names_and_aliases() {
        assert_eq!(find("?").map(|c| c.name), Some("help"));
        assert_eq!(find("reset").map(|c| c.name), Some("clear"));
        assert_eq!(find("reload").map(|c| c.name), Some("reload-extensions"));
        assert!(find("expert").is_none());
        let mut names: Vec<_> = COMMANDS
            .iter()
            .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
            .collect();
        let n = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), n, "a name or alias is taken twice");
    }

    #[test]
    fn replies_format_like_node() {
        assert_eq!(
            stop_reply(0, 0, "No running agents to stop"),
            "No running agents to stop."
        );
        assert_eq!(
            stop_reply(2, 1, "x"),
            "Stopped 2 running agents; 1 queued message dropped."
        );
        assert_eq!(
            stop_reply(1, 3, "x"),
            "Stopped 1 running agent; 3 queued messages dropped."
        );
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(999), "999");
        assert_eq!(utf16_prefix("a😀b", 2), "a\u{FFFD}");
        assert!(credential_template("use {{ SECRET:x}}"));
        assert!(credential_template("${ vault.key}"));
        assert!(!credential_template("plain"));
    }
}
