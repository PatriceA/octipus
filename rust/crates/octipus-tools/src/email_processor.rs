//! The `email-processor` tool group (`src/tools/email-processor/index.ts`):
//! batches of mail summaries read through the `google-workspace` or
//! `microsoft365` group, reply drafts saved in the mailbox and the
//! `email_handled` record the inbox watch reads.
//!
//! Node's handlers call the provider group's registered `execute`, so each
//! search and read goes through the whole middleware again
//! ([`crate::middleware::nested_dispatch`]) with the outer call's context.

use std::future::Future;
use std::sync::Arc;

use octipus_models::js;
use serde_json::{Map, Value, json};

use crate::middleware::nested_dispatch;
use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "email-processor";

/// `EMAIL_OUTCOMES`.
pub const EMAIL_OUTCOMES: [&str; 7] = [
    "no_action",
    "task",
    "notified",
    "drafted",
    "replied",
    "archived",
    "other",
];

const PROVIDER: &str = "Email provider: gmail or outlook";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "process",
        description: "Process and classify emails",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "draft",
        description: "Save reply drafts in your mailbox (never sent)",
        default_level: Level::Allow,
        dangerous: false,
    },
];

const INSTRUCTION: &str = "Process each email and decide: reply, label, archive, delete, task, or skip. Use the email tools directly for actions (gmail_reply/mail_reply, gmail_label, gmail_delete/mail_delete). When an email needs something from the user, create_task with source \"email\", the subject as title and the sender in notes, so it lands on their to-do list. Pass nextPageToken to process_emails to get the next batch.";

/// The mailbox side: `saveReplyDraft` and `markEmailHandled`.
pub trait EmailProcessorHost: Send + Sync + 'static {
    /// `saveReplyDraft(user, provider, id, body)`: the `SavedDraft` object
    /// (`draftId`, `provider`, `to`, `subject`), or the thrown message.
    fn save_reply_draft(
        &self,
        user: &str,
        provider: &str,
        id: &str,
        body: &str,
    ) -> impl Future<Output = Result<Value, String>> + Send;
    /// `markEmailHandled` (upsert on user, provider, message id).
    fn mark_handled(
        &self,
        user: &str,
        provider: &str,
        id: &str,
        outcome: &str,
        note: Option<&str>,
        task: Option<&str>,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

pub struct EmailProcessor<H> {
    google: Option<Arc<dyn ToolGroup>>,
    microsoft: Option<Arc<dyn ToolGroup>>,
    host: H,
    handlers: Vec<Handler>,
}

fn handlers() -> Vec<Handler> {
    let p = ("provider", "string", PROVIDER, true, None);
    vec![
        Handler {
            name: "process_emails",
            description: "Fetch and return emails one-by-one for processing. Returns a batch of email summaries with IDs. The agent should process each one and decide on actions (reply, label, archive, delete, flag). Use page_token/skip to continue to the next batch.",
            parameters: parameter_schema(&[
                p.clone(),
                (
                    "query",
                    "string",
                    "Search query (e.g., \"is:unread\", \"from:boss@company.com\")",
                    false,
                    Some(json!("is:unread")),
                ),
                (
                    "batch_size",
                    "number",
                    "Number of emails per batch (default: 5)",
                    false,
                    Some(json!(5)),
                ),
                (
                    "page_token",
                    "string",
                    "Continuation token from previous batch (Gmail nextPageToken or Outlook nextSkip as string)",
                    false,
                    None,
                ),
            ]),
            permission_action: "process",
        },
        Handler {
            name: "get_email_summary",
            description: "Get a detailed structured summary of a single email for processing decisions.",
            parameters: parameter_schema(&[
                p.clone(),
                ("id", "string", "Email message ID", true, None),
            ]),
            permission_action: "process",
        },
        Handler {
            name: "save_reply_draft",
            description: "Save a reply to an email as a DRAFT in the owner's mailbox (Gmail Drafts / Outlook Drafts), threaded under the original. Nothing is sent: the owner reviews and sends it. Use this instead of sending whenever an answer is needed and you were not explicitly told to send.",
            parameters: parameter_schema(&[
                p.clone(),
                (
                    "id",
                    "string",
                    "The message ID of the email being answered",
                    true,
                    None,
                ),
                (
                    "body",
                    "string",
                    "The reply text (plain text, no quoted original)",
                    true,
                    None,
                ),
            ]),
            permission_action: "draft",
        },
        Handler {
            name: "mark_email_handled",
            description: "Record what was done with an email: no_action, task, notified, drafted, replied, archived or other. The inbox watch (heartbeat) then does not show it again. Call it for every email you were asked to look at, including the ones that needed nothing.",
            parameters: parameter_schema(&[
                p,
                ("id", "string", "Email message ID", true, None),
                (
                    "outcome",
                    "string",
                    "One of: no_action, task, notified, drafted, replied, archived, other",
                    true,
                    None,
                ),
                (
                    "note",
                    "string",
                    "One line on what you did, for the owner",
                    false,
                    None,
                ),
                (
                    "task_id",
                    "string",
                    "The task you created for it, if any",
                    false,
                    None,
                ),
            ]),
            permission_action: "process",
        },
    ]
}

/// `mailboxProvider(name)`.
#[must_use]
pub fn mailbox_provider(name: Option<&Value>) -> Option<&'static str> {
    match name.and_then(Value::as_str) {
        Some("gmail" | "google") => Some("google"),
        Some("outlook" | "microsoft" | "m365") => Some("microsoft"),
        _ => None,
    }
}

/// JavaScript's `a || b` over optional JSON (`None` = `undefined`).
fn or(a: Option<&Value>, b: Option<&Value>) -> Option<Value> {
    if truthy(a) { a } else { b }.cloned()
}

/// `String(v)`.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `parseInt(s, 10)` as a JSON number (`NaN` serializes as `null`).
fn parse_int(s: &str) -> Value {
    let t = js::trim(s);
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end]
        .parse::<i64>()
        .map_or(Value::Null, |n| json!(sign * n))
}

/// `s.slice(0, n)` in UTF-16 units.
fn slice16(s: &str, n: usize) -> &str {
    &s[..js::utf16_to_byte(s, n)]
}

/// One batch entry from the listed `msg` and its full read (`None`: the
/// read threw).
fn summarize(msg: &Value, read: Option<&Value>) -> Value {
    let m = |k: &str| msg.get(k);
    let mut out = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            out.insert(k.into(), v);
        }
    };
    let Some(e) = read else {
        put("id", m("id").cloned());
        put("subject", m("subject").cloned());
        put("from", m("from").cloned());
        put("error", Some(json!("Failed to fetch full email")));
        return Value::Object(out);
    };
    let d = |k: &str| e.get(k);
    put("id", m("id").cloned());
    put("from", or(d("from"), m("from")));
    put("to", or(or(d("to"), d("toRecipients")).as_ref(), m("to")));
    put("subject", or(d("subject"), m("subject")));
    put(
        "date",
        or(or(d("date"), m("date")).as_ref(), m("receivedDateTime")),
    );
    let body = match d("body") {
        Some(Value::String(b)) => Some(json!(slice16(b, 300))),
        _ => d("bodyPreview").cloned(),
    };
    put(
        "snippet",
        or(or(m("snippet"), m("bodyPreview")).as_ref(), body.as_ref()),
    );
    put(
        "labels",
        or(or(d("labelIds"), d("labels")).as_ref(), d("categories")),
    );
    put("threadId", d("threadId").cloned());
    put("isRead", d("isRead").cloned());
    Value::Object(out)
}

impl<H: EmailProcessorHost> EmailProcessor<H> {
    /// The group over the registry's provider groups (`None`: not
    /// registered, as `registry.get` misses).
    pub fn new(
        google: Option<Arc<dyn ToolGroup>>,
        microsoft: Option<Arc<dyn ToolGroup>>,
        host: H,
    ) -> Self {
        Self {
            google,
            microsoft,
            host,
            handlers: handlers(),
        }
    }

    /// `(toolId, search, read, tool)` for `provider`.
    fn provider(
        &self,
        provider: Option<&Value>,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        Option<&Arc<dyn ToolGroup>>,
    ) {
        if provider.and_then(Value::as_str) == Some("outlook") {
            (
                "microsoft365",
                "mail_search",
                "mail_read",
                self.microsoft.as_ref(),
            )
        } else {
            (
                "google-workspace",
                "gmail_search",
                "gmail_read",
                self.google.as_ref(),
            )
        }
    }

    async fn process(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let outlook = args.get("provider").and_then(Value::as_str) == Some("outlook");
        let (tool_id, search, read, tool) = self.provider(args.get("provider"));
        let Some(tool) = tool else {
            return Ok(
                json!({ "error": format!("Email provider tool '{tool_id}' not found or not configured") }),
            );
        };
        let mut search_args = Map::new();
        search_args.insert(
            "query".into(),
            or(args.get("query"), Some(&json!("is:unread"))).unwrap_or(Value::Null),
        );
        search_args.insert(
            "limit".into(),
            or(args.get("batch_size"), Some(&json!(5))).unwrap_or(Value::Null),
        );
        if let Some(token) = args.get("page_token").filter(|v| truthy(Some(v))) {
            if outlook {
                search_args.insert("skip".into(), parse_int(&js_string(token)));
            } else {
                search_args.insert("page_token".into(), token.clone());
            }
        }
        let has = |name: &str| tool.handlers().iter().any(|h| h.name == name);
        if !has(search) {
            return Ok(
                json!({ "error": format!("Search tool '{search}' not found on provider '{tool_id}'") }),
            );
        }
        let list = nested_dispatch(tool, search, &search_args, ctx).await?;
        let messages = or(list.get("messages"), list.get("emails"))
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        if messages.is_empty() {
            return Ok(json!({
                "emails": [],
                "totalInBatch": 0,
                "hasMore": false,
                "message": "No emails matching the query.",
            }));
        }
        if !has(read) {
            return Ok(
                json!({ "error": format!("Read tool '{read}' not found on provider '{tool_id}'") }),
            );
        }
        let mut summaries = Vec::with_capacity(messages.len());
        for msg in &messages {
            let mut read_args = Map::new();
            if let Some(id) = msg.get("id") {
                read_args.insert("id".into(), id.clone());
            }
            let read = nested_dispatch(tool, read, &read_args, ctx).await;
            summaries.push(summarize(msg, read.ok().as_ref()));
        }
        let has_more = truthy(list.get("nextPageToken")) || truthy(list.get("hasMore"));
        let next = if truthy(list.get("nextPageToken")) {
            list.get("nextPageToken").cloned()
        } else {
            list.get("nextSkip").map(|s| json!(js_string(s)))
        };
        let mut out = Map::new();
        let total = summaries.len();
        out.insert("emails".into(), Value::Array(summaries));
        out.insert("totalInBatch".into(), json!(total));
        out.insert("hasMore".into(), json!(has_more));
        if let Some(next) = next {
            out.insert("nextPageToken".into(), next);
        }
        out.insert("instruction".into(), json!(INSTRUCTION));
        Ok(Value::Object(out))
    }

    async fn summary(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let (tool_id, _, read, tool) = self.provider(args.get("provider"));
        let Some(tool) = tool else {
            return Ok(json!({ "error": format!("Email provider tool '{tool_id}' not found") }));
        };
        if !tool.handlers().iter().any(|h| h.name == read) {
            return Ok(
                json!({ "error": format!("Read tool '{read}' not found on provider '{tool_id}'") }),
            );
        }
        let mut read_args = Map::new();
        if let Some(id) = args.get("id") {
            read_args.insert("id".into(), id.clone());
        }
        nested_dispatch(tool, read, &read_args, ctx).await
    }

    async fn draft(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Value {
        let Some(provider) = mailbox_provider(args.get("provider")) else {
            return json!({ "error": "provider must be gmail or outlook" });
        };
        let id = match args.get("id") {
            Some(Value::String(id)) if !id.is_empty() => id,
            _ => return json!({ "error": "id is required" }),
        };
        let body = match args.get("body") {
            Some(Value::String(b)) if !js::trim(b).is_empty() => b,
            _ => return json!({ "error": "body is required" }),
        };
        match self
            .host
            .save_reply_draft(&ctx.user_id, provider, id, body)
            .await
        {
            Ok(Value::Object(draft)) => {
                let mut out = Map::new();
                out.insert("saved".into(), json!(true));
                out.extend(draft);
                out.insert(
                    "note".into(),
                    json!("Saved as a draft in the mailbox. It was NOT sent."),
                );
                Value::Object(out)
            }
            Ok(_) => {
                json!({ "saved": true, "note": "Saved as a draft in the mailbox. It was NOT sent." })
            }
            Err(error) => json!({ "error": error }),
        }
    }

    async fn handled(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let Some(provider) = mailbox_provider(args.get("provider")) else {
            return Ok(json!({ "error": "provider must be gmail or outlook" }));
        };
        let id = match args.get("id") {
            Some(Value::String(id)) if !id.is_empty() && js::utf16_len(id) <= 500 => id,
            _ => return Ok(json!({ "error": "id is required" })),
        };
        let Some(outcome) = args
            .get("outcome")
            .and_then(Value::as_str)
            .filter(|o| EMAIL_OUTCOMES.contains(o))
        else {
            return Ok(
                json!({ "error": format!("outcome must be one of: {}", EMAIL_OUTCOMES.join(", ")) }),
            );
        };
        let task = args
            .get("task_id")
            .and_then(Value::as_str)
            .filter(|t| t.len() == 36 && t.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));
        // `note.replace(/\s+/g, ' ').trim().slice(0, 500)`; empty is null.
        let note = args
            .get("note")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(|n| {
                let flat = n
                    .split(js::js_space)
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                slice16(&flat, 500).to_owned()
            });
        self.host
            .mark_handled(&ctx.user_id, provider, id, outcome, note.as_deref(), task)
            .await
            .map_err(ToolError::Failed)?;
        Ok(json!({ "recorded": true, "id": id, "outcome": outcome }))
    }
}

impl<H: EmailProcessorHost> ToolGroup for EmailProcessor<H> {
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
            "process_emails" => rt.block_on(self.process(args, ctx)),
            "get_email_summary" => rt.block_on(self.summary(args, ctx)),
            "save_reply_draft" => Ok(rt.block_on(self.draft(args, ctx))),
            "mark_email_handled" => rt.block_on(self.handled(args, ctx)),
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_helpers_match_node() {
        assert_eq!(parse_int(" 12abc"), json!(12));
        assert_eq!(parse_int("-3"), json!(-3));
        assert_eq!(parse_int("x"), Value::Null);
        assert_eq!(or(Some(&json!("")), Some(&json!("b"))), Some(json!("b")));
        assert_eq!(or(Some(&json!("")), None), None);
        assert_eq!(mailbox_provider(Some(&json!("m365"))), Some("microsoft"));
        assert_eq!(mailbox_provider(Some(&json!("yahoo"))), None);
        assert_eq!(slice16("a😀b", 2), "a😀");
    }
}
