//! The `messaging` tool group (`src/tools/messaging/index.ts`): send to a
//! chat the caller may notify, message a user's own linked chats, list the
//! registered channels and the users' channel contacts.
//!
//! The channel registry, the target check (`resolveTarget`) and the adapters
//! live in the API crate; [`MessagingHost`] is that side.
//!
//! Not ported: `channel_history` / `channel_search` (the Slack and Teams read
//! clients of `src/core/channels/*-read.ts`) answer Node's "not connected"
//! result while no read client exists; file attachments are checked like
//! Node checks them, but the Rust adapters send text only, so a file is
//! reported as not delivered (Node's `partial` result).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, WorkspaceConfig, WorkspaceFs};

const ID: &str = "messaging";
const MAX_ATTACHMENTS: usize = 5;
const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;
const DEDUP_WINDOW: Duration = Duration::from_mins(1);
/// `EXTERNAL_CHANNEL_TYPES` then `webchat`, as the description lists them.
const CHANNEL_TYPES: &str = "telegram, slack, discord, mattermost, teams, whatsapp, email, webchat";
const NOT_CONNECTED_SLACK: &str =
    "Slack is not connected. Configure the bot token on the Channels settings page.";
const NOT_CONNECTED_M365: &str = "Microsoft 365 is not connected for this user. Connect the Microsoft account in Settings > Integrations.";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "send",
        description: "Send messages to connected channels on behalf of the user",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "list",
        description: "List connected channels and user contacts",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "read",
        description: "Read and search the history of channels the account can already see",
        default_level: Level::Allow,
        dangerous: false,
    },
];

/// The API side: channel registry, target check and delivery.
pub trait MessagingHost: Send + Sync + 'static {
    /// `umi.getAllChannels()` as `{ type, name, connected }` rows.
    fn channels(&self) -> Vec<Value>;
    /// `umi.isChannelAvailable(type)`: registered and connected.
    fn available(&self, kind: &str) -> bool;
    /// `resolveTarget(loadNotifyScope(user), kind, target)`: `Ok(Err(msg))`
    /// when the user may not message it.
    fn allowed(
        &self,
        user: &str,
        kind: &str,
        target: &str,
    ) -> impl Future<Output = Result<Result<(), String>, String>> + Send;
    /// `sendResolved`/`deliver` of an allowed target: the failure message.
    /// `session` is the sending run's: a reply to a routine's message in the
    /// user's own chat carries it on.
    fn send(
        &self,
        user: &str,
        kind: &str,
        target: &str,
        text: &str,
        session: Option<&str>,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// `ownerTargets(loadNotifyScope(user))`: `(channel type, chat id)`.
    fn owner_targets(
        &self,
        user: &str,
    ) -> impl Future<Output = Result<Vec<(String, String)>, String>> + Send;
    /// `userRepository.findById(id)`: `Some(is_admin)` when the user exists.
    fn user_admin(&self, id: &str) -> impl Future<Output = Result<Option<bool>, String>> + Send;
    /// `userRepository.listLocal()` as `(id, username, channel_bindings)`.
    fn local_users(
        &self,
    ) -> impl Future<Output = Result<Vec<(String, String, Value)>, String>> + Send;
    /// A Slack bot token is configured (`slackBotClient()`).
    fn slack_connected(&self) -> bool {
        false
    }
}

pub struct Messaging<H> {
    host: H,
    workspace: WorkspaceConfig,
    handlers: Vec<Handler>,
}

/// `RECENT_SENDS`: per process, like Node's in-memory map.
// ponytail: 60 s in-memory window; a shared store if fronts multiply.
static RECENT: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

fn recently_sent(key: &str) -> bool {
    let mut recent = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
    let map = recent.get_or_insert_with(HashMap::new);
    let now = Instant::now();
    map.retain(|_, exp| *exp > now);
    map.contains_key(key)
}

fn mark_sent(key: String) {
    let mut recent = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
    recent
        .get_or_insert_with(HashMap::new)
        .insert(key, Instant::now() + DEDUP_WINDOW);
}

fn content_hash(s: &str) -> String {
    use std::fmt::Write;
    Sha256::digest(s.as_bytes())
        .iter()
        .take(8)
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn s<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `String(x)` of an attachment path entry.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

/// One checked workspace file: `(filename, size)`.
type Attachment = (String, u64);

fn schema(props: &Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required })
}

fn handlers() -> Vec<Handler> {
    let attachments = json!({ "type": "array", "description": format!("Workspace files to send with it (images, audio, documents; at most {MAX_ATTACHMENTS})"), "items": { "type": "string" } });
    vec![
        Handler {
            name: "send_message",
            description: "Send a message to a specific channel and target ID. The target must be one of your own linked chats (Settings → Channels), `webchat:<your user id>` for the web app, or a shared destination an admin approved under Admin → Notification destinations; anything else is refused. Use list_channels to see available channels.",
            parameters: schema(
                &json!({
                    "channel": { "type": "string", "description": format!("Channel type: {CHANNEL_TYPES}") },
                    "target": { "type": "string", "description": "Target chat id: your own linked chat, your user id for webchat, or an approved shared destination" },
                    "message": { "type": "string", "description": "Message content to send" },
                    "reply_to": { "type": "string", "description": "Thread or message ID to reply to (optional)" },
                    "attachments": attachments,
                }),
                &["channel", "target", "message"],
            ),
            permission_action: "send_message",
        },
        Handler {
            name: "send_to_user",
            description: "Send a message to a user on their linked channels (all verified ones, or one channel). You can only message yourself; admins can message any user, but only from an attended session (never from hooks, cron or heartbeat runs).",
            parameters: schema(
                &json!({
                    "user_id": { "type": "string", "description": "User ID to send to (your own, unless you are an admin in an attended session)" },
                    "message": { "type": "string", "description": "Message content" },
                    "channel": { "type": "string", "description": "Specific channel to use (optional — sends to all verified channels if omitted)" },
                    "attachments": attachments,
                }),
                &["user_id", "message"],
            ),
            permission_action: "send_to_user",
        },
        Handler {
            name: "list_channels",
            description: "List all registered messaging channels and their connection status.",
            parameters: schema(&json!({}), &[]),
            permission_action: "list",
        },
        Handler {
            name: "list_contacts",
            description: "List users who have linked channel accounts. Shows which channels each user can be reached on.",
            parameters: schema(&json!({}), &[]),
            permission_action: "list",
        },
        Handler {
            name: "channel_history",
            description: "Read recent messages from a Slack channel or a Microsoft Teams channel or chat — this is how you answer \"what did the team decide yesterday\". Slack: `target` is the channel name (with or without the #) or its id, and the bot must be in the channel. Teams: `target` is \"Team/Channel\" (e.g. \"Engineering/General\") or a chat id, and it reads as the signed-in user, so you see exactly what they can see. Pass `thread` with a message id to read one thread instead of the channel.",
            parameters: schema(
                &json!({
                    "channel": { "type": "string", "description": "slack or teams", "enum": ["slack", "teams"] },
                    "target": { "type": "string", "description": "Slack: channel name or id. Teams: \"Team/Channel\" or a chat id." },
                    "limit": { "type": "number", "description": "Maximum messages to return (default 50, max 200)", "default": 50 },
                    "after": { "type": "string", "description": "Only messages at or after this ISO-8601 time" },
                    "before": { "type": "string", "description": "Only messages at or before this ISO-8601 time" },
                    "thread": { "type": "string", "description": "Read the replies to this message id instead of the channel" },
                }),
                &["channel", "target"],
            ),
            permission_action: "read",
        },
        Handler {
            name: "channel_search",
            description: "Search messages. Teams searches everything the signed-in user can see. Slack needs either a configured user token (Slack does not let bots search) or a `target` channel to scan — without one of those it will tell you so rather than return nothing.",
            parameters: schema(
                &json!({
                    "channel": { "type": "string", "description": "slack or teams", "enum": ["slack", "teams"] },
                    "query": { "type": "string", "description": "Search terms. Quote a phrase to match it whole." },
                    "target": { "type": "string", "description": "Restrict to one channel (Slack: required when no user token is configured)" },
                    "limit": { "type": "number", "description": "Maximum messages to return (default 25, max 100)", "default": 25 },
                    "after": { "type": "string", "description": "Only messages at or after this ISO-8601 time" },
                }),
                &["channel", "query"],
            ),
            permission_action: "read",
        },
    ]
}

impl<H: MessagingHost> Messaging<H> {
    #[must_use]
    pub fn new(host: H, workspace: WorkspaceConfig) -> Self {
        Self {
            host,
            workspace,
            handlers: handlers(),
        }
    }

    /// `messageAttachments`: the checked files, or the refusal.
    fn attachments(
        &self,
        raw: Option<&Value>,
        ctx: &ToolContext,
    ) -> Result<Vec<Attachment>, String> {
        let list = match raw {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Array(a)) => a,
            Some(_) => return Err("attachments must be a list of workspace paths".into()),
        };
        let paths: Vec<String> = list
            .iter()
            .map(js_string)
            .filter(|p| !p.is_empty())
            .collect();
        if paths.len() > MAX_ATTACHMENTS {
            return Err(format!(
                "At most {MAX_ATTACHMENTS} attachments per message."
            ));
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let Ok(fs) = WorkspaceFs::for_agent(&self.workspace, ctx) else {
            return Err("This run has no workspace to send files from.".into());
        };
        let mut out = Vec::new();
        for path in paths {
            let Ok(abs) = fs.resolve(&path) else {
                return Err(format!("'{path}' is outside your workspace."));
            };
            let Some(meta) = std::fs::metadata(&abs)
                .ok()
                .filter(std::fs::Metadata::is_file)
            else {
                return Err(format!("No file at '{path}'."));
            };
            if meta.len() > MAX_ATTACHMENT_BYTES {
                #[allow(clippy::cast_precision_loss)] // MB for a message
                let mb = (meta.len() as f64 / 1024.0 / 1024.0).round();
                return Err(format!("'{path}' is {mb} MB; at most 20 MB per file."));
            }
            let name = std::path::Path::new(&abs)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push((name, meta.len()));
        }
        Ok(out)
    }

    async fn send_message(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Value {
        let (channel, target, message) =
            (s(args, "channel"), s(args, "target"), s(args, "message"));
        match self.host.allowed(&ctx.user_id, channel, target).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) | Err(error) => {
                tracing::warn!(user = %ctx.user_id, agent = %ctx.agent_id, channel, target, "send_message to a target the user may not notify; refused");
                return json!({ "success": false, "error": error });
            }
        }
        if channel != "webchat" && channel != "api" && !self.host.available(channel) {
            return json!({ "success": false, "error": format!("Channel {channel} is not connected") });
        }
        let files = match self.attachments(args.get("attachments"), ctx) {
            Ok(f) => f,
            Err(error) => return json!({ "success": false, "error": error }),
        };
        let key = format!(
            "msg {channel} {target} {} {}",
            content_hash(message),
            file_key(&files)
        );
        if recently_sent(&key) {
            return json!({ "success": true, "deduped": true, "channel": channel, "target": target, "note": "Identical message already sent to this target moments ago — suppressed to avoid duplicate notifications." });
        }
        if let Err(error) = self
            .host
            .send(
                &ctx.user_id,
                channel,
                target,
                message,
                Some(&ctx.session_id),
            )
            .await
        {
            return json!({ "success": false, "error": error });
        }
        if !files.is_empty() {
            return json!({ "success": false, "partial": true, "channel": channel, "target": target, "error": format!("The message was sent, but not {}", undelivered(&files)) });
        }
        mark_sent(key);
        json!({ "success": true, "channel": channel, "target": target })
    }

    async fn send_to_user(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let target_user = args.get("user_id").and_then(Value::as_str);
        if target_user != Some(ctx.user_id.as_str()) {
            // `canPromptHuman`: `attended` when set, else `root`. Every
            // native caller that reaches this group leaves `attended` unset
            // or false with `root` false, so `root` decides.
            // ponytail: carry `attended` on ToolContext if an attended non-root caller appears.
            if !ctx.root {
                return Ok(
                    json!({ "success": false, "error": "An unattended run can only send_to_user you, admin or not" }),
                );
            }
            if self.host.user_admin(&ctx.user_id).await? != Some(true) {
                return Ok(
                    json!({ "success": false, "error": "send_to_user can only message you (admins can message any user from an attended session)" }),
                );
            }
        }
        let user = target_user.unwrap_or_default();
        if self.host.user_admin(user).await?.is_none() {
            return Ok(json!({ "success": false, "error": "User not found" }));
        }
        let verified = self.host.owner_targets(user).await?;
        if verified.is_empty() {
            return Ok(
                json!({ "success": false, "error": "User has no verified channel bindings" }),
            );
        }
        let only = args
            .get("channel")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty());
        let targets: Vec<_> = verified
            .into_iter()
            .filter(|(kind, _)| only.is_none_or(|c| c == kind))
            .collect();
        if targets.is_empty() {
            return Ok(
                json!({ "success": false, "error": format!("User has no verified binding for channel: {}", only.unwrap_or_default()) }),
            );
        }
        let files = match self.attachments(args.get("attachments"), ctx) {
            Ok(f) => f,
            Err(error) => return Ok(json!({ "success": false, "error": error })),
        };
        let message = s(args, "message");
        let key = format!(
            "user {user} {} {} {}",
            only.unwrap_or("all"),
            content_hash(message),
            file_key(&files)
        );
        if recently_sent(&key) {
            return Ok(
                json!({ "success": true, "deduped": true, "note": "Identical message already sent to this user moments ago — suppressed to avoid duplicate notifications." }),
            );
        }
        let mut results = Vec::new();
        for (kind, id) in targets {
            if !self.host.available(&kind) {
                results.push(
                    json!({ "channel": kind, "success": false, "error": "Channel not connected" }),
                );
                continue;
            }
            let row = match self
                .host
                .send(user, &kind, &id, message, Some(&ctx.session_id))
                .await
            {
                Ok(()) if files.is_empty() => json!({ "channel": kind, "success": true }),
                Ok(()) => {
                    json!({ "channel": kind, "success": false, "error": format!("sent without {}", undelivered(&files)) })
                }
                Err(error) => json!({ "channel": kind, "success": false, "error": error }),
            };
            results.push(row);
        }
        let any = results.iter().any(|r| r["success"] == true);
        if any {
            mark_sent(key);
        }
        Ok(json!({ "success": any, "results": results }))
    }

    async fn list_contacts(&self) -> Result<Value, String> {
        let contacts: Vec<Value> = self
            .host
            .local_users()
            .await?
            .into_iter()
            .filter_map(|(id, username, bindings)| {
                let bindings = match bindings {
                    Value::String(s) => serde_json::from_str(&s).ok()?,
                    other => other,
                };
                let verified: Vec<Value> = bindings
                    .as_array()?
                    .iter()
                    .filter(|b| crate::truthy(b.get("isVerified")))
                    .map(|b| {
                        // `undefined` fields drop out of the JSON, as in Node.
                        let mut row = Map::new();
                        for (to, from) in [
                            ("type", "channelType"),
                            ("channelUserId", "channelUserId"),
                            ("channelUserName", "channelUserName"),
                        ] {
                            if let Some(v) = b.get(from) {
                                row.insert(to.into(), v.clone());
                            }
                        }
                        Value::Object(row)
                    })
                    .collect();
                if verified.is_empty() {
                    return None;
                }
                let display = if username.is_empty() {
                    id.clone()
                } else {
                    username
                };
                Some(json!({ "userId": id, "displayName": display, "channels": verified }))
            })
            .collect();
        Ok(json!({ "contacts": contacts }))
    }

    /// `readHistory` / `searchMessages` up to the read client, which is not ported.
    fn read(&self, name: &str, args: &Map<String, Value>, ctx: &ToolContext) -> Value {
        let channel = args
            .get("channel")
            .map(js_string)
            .unwrap_or_default()
            .to_lowercase();
        let search = name == "channel_search";
        if search
            && args
                .get("query")
                .map(js_string)
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            return json!({ "error": "query is empty" });
        }
        let verb = if search {
            "channel_search"
        } else {
            "channel_history"
        };
        match channel.as_str() {
            "slack"
                if search
                    && args
                        .get("target")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t.trim().is_empty()) =>
            {
                json!({ "error": "Slack does not allow bots to search. Either set a Slack user token (xoxp-) on the Channels settings page, or pass `target` to scan one channel's recent history." })
            }
            "slack" if !self.host.slack_connected() => json!({ "error": NOT_CONNECTED_SLACK }),
            "slack" => {
                json!({ "error": "Reading Slack history is not available on this server yet." })
            }
            "teams" if ctx.user_id.is_empty() => {
                json!({ "error": if search { "Searching Teams needs a signed-in user — it searches as that user." } else { "Reading Teams needs a signed-in user — it reads as that user, not as the bot." } })
            }
            "teams" => json!({ "error": NOT_CONNECTED_M365 }),
            other => {
                json!({ "error": format!("{verb} supports slack and teams, not \"{other}\"") })
            }
        }
    }
}

fn file_key(files: &[Attachment]) -> String {
    files
        .iter()
        .map(|(n, size)| format!("{n}:{size}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn undelivered(files: &[Attachment]) -> String {
    files
        .iter()
        .map(|(n, _)| format!("{n} (this channel cannot send files yet)"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl<H: MessagingHost> ToolGroup for Messaging<H> {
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
            "send_message" => Ok(rt.block_on(self.send_message(args, ctx))),
            "send_to_user" => rt
                .block_on(self.send_to_user(args, ctx))
                .map_err(ToolError::Failed),
            "list_channels" => Ok(json!({ "channels": self.host.channels() })),
            "list_contacts" => rt.block_on(self.list_contacts()).map_err(ToolError::Failed),
            "channel_history" | "channel_search" => Ok(self.read(name, args, ctx)),
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;

    impl MessagingHost for Fake {
        fn channels(&self) -> Vec<Value> {
            vec![json!({ "type": "webchat", "name": "Web Chat", "connected": true })]
        }
        fn available(&self, kind: &str) -> bool {
            kind == "webchat"
        }
        async fn allowed(
            &self,
            user: &str,
            kind: &str,
            target: &str,
        ) -> Result<Result<(), String>, String> {
            Ok(if kind == "webchat" && target == user {
                Ok(())
            } else {
                Err(format!("{kind}:{target} is not linked to you"))
            })
        }
        async fn send(
            &self,
            _: &str,
            _: &str,
            target: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<(), String> {
            if target == "offline" {
                Err("No open chat page for user: offline".into())
            } else {
                Ok(())
            }
        }
        async fn owner_targets(&self, _: &str) -> Result<Vec<(String, String)>, String> {
            Ok(Vec::new())
        }
        async fn user_admin(&self, id: &str) -> Result<Option<bool>, String> {
            Ok((id == "me").then_some(false))
        }
        async fn local_users(&self) -> Result<Vec<(String, String, Value)>, String> {
            Ok(vec![
                (
                    "a".into(),
                    String::new(),
                    json!(r#"[{"isVerified":true,"channelType":"telegram","channelUserId":"1"}]"#),
                ),
                ("b".into(), "bob".into(), json!([{ "isVerified": false }])),
            ])
        }
    }

    fn ctx(root: bool) -> ToolContext {
        ToolContext {
            user_id: "me".into(),
            root,
            ..ToolContext::default()
        }
    }

    fn run(name: &str, args: &Value, root: bool) -> Value {
        let name = name.to_owned();
        let group = Messaging::new(
            Fake,
            WorkspaceConfig {
                root_path: String::new(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        let args = args.as_object().cloned().unwrap_or_default();
        rt.block_on(async {
            tokio::task::spawn_blocking(move || group.run(&name, &args, &ctx(root)))
                .await
                .unwrap()
        })
        .unwrap()
    }

    #[test]
    fn mirrors_node_answers() {
        assert_eq!(
            run("list_channels", &json!({}), false),
            json!({ "channels": [{ "type": "webchat", "name": "Web Chat", "connected": true }] })
        );
        assert_eq!(
            run(
                "send_message",
                &json!({ "channel": "webchat", "target": "nobody", "message": "hi" }),
                false
            ),
            json!({ "success": false, "error": "webchat:nobody is not linked to you" })
        );
        let ok = json!({ "channel": "webchat", "target": "me", "message": "unique-k4" });
        assert_eq!(
            run("send_message", &ok.clone(), false),
            json!({ "success": true, "channel": "webchat", "target": "me" })
        );
        assert_eq!(run("send_message", &ok, false)["deduped"], true);
        assert_eq!(
            run(
                "send_message",
                &json!({ "channel": "webchat", "target": "me", "message": "x", "attachments": "a" }),
                false
            )["error"],
            "attachments must be a list of workspace paths"
        );
        assert_eq!(
            run(
                "send_to_user",
                &json!({ "user_id": "other", "message": "x" }),
                false
            )["error"],
            "An unattended run can only send_to_user you, admin or not"
        );
        assert_eq!(
            run(
                "send_to_user",
                &json!({ "user_id": "other", "message": "x" }),
                true
            )["error"],
            "send_to_user can only message you (admins can message any user from an attended session)"
        );
        assert_eq!(
            run(
                "send_to_user",
                &json!({ "user_id": "me", "message": "x" }),
                false
            )["error"],
            "User has no verified channel bindings"
        );
        assert_eq!(
            run("list_contacts", &json!({}), false),
            json!({ "contacts": [{ "userId": "a", "displayName": "a", "channels": [{ "type": "telegram", "channelUserId": "1" }] }] })
        );
        assert_eq!(
            run(
                "channel_history",
                &json!({ "channel": "irc", "target": "x" }),
                false
            )["error"],
            "channel_history supports slack and teams, not \"irc\""
        );
        assert_eq!(
            run(
                "channel_search",
                &json!({ "channel": "slack", "query": " " }),
                false
            )["error"],
            "query is empty"
        );
    }
}
