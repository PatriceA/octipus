//! `google-workspace` (src/tools/google-workspace/*.ts): Gmail, Calendar,
//! Drive, Sheets, Docs, Contacts and Tasks over Google's REST APIs.
//!
//! Same shape as [`crate::microsoft365`]: every handler is one or a few API
//! calls with the user's delegated token from [`OAuthTokens`] (provider
//! `google`). Node calls absolute URLs on several hosts; here each URL is
//! `root + host/path`, `root` being `https://` or a test's fake.
//!
//! JavaScript semantics kept: `||` defaults, truthiness, `String(v)` of
//! arguments in URLs, `encodeURIComponent`, `JSON.parse(String(v))` of
//! `sheets_write`, the `TypeError` texts of the Gmail list mapping and the
//! `Promise.all` rejection that a synchronous throw wins.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::future::join_all;
use octipus_models::js;
use reqwest::Method;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Map, Value, json};

use crate::git::js_string;
use crate::microsoft365::{
    OAuthTokens, fetch_error, js_template, json_body, ok_or_api_error, raw, str_arg,
};
use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

/// Prefix of every Google API URL.
pub const GOOGLE_ROOT: &str = "https://";
const ID: &str = "google-workspace";
const TIMEOUT: Duration = Duration::from_secs(30);
const API: &str = "Google API";
const NOT_CONNECTED: &str =
    "Google Workspace not connected. Connect your Google account in Settings > Integrations.";
const GMAIL: &str = "gmail.googleapis.com/gmail/v1/users/me";
const CALENDAR: &str = "www.googleapis.com/calendar/v3";
const DRIVE: &str = "www.googleapis.com/drive/v3";
const DRIVE_UPLOAD: &str = "www.googleapis.com/upload/drive/v3";
const SHEETS: &str = "sheets.googleapis.com/v4";
const DOCS: &str = "docs.googleapis.com/v1";
const PEOPLE: &str = "people.googleapis.com/v1";
const TASKS: &str = "tasks.googleapis.com/tasks/v1";
const METADATA: &str = "?format=metadata&metadataHeaders=From&metadataHeaders=To&metadataHeaders=Subject&metadataHeaders=Date";
const BOUNDARY: &str = "-------googleworkspace_boundary";
const BATCH_INSTRUCTION: &str = "Process each email and decide: reply, label, archive, delete, or skip. Use the gmail tools directly for actions. Call gmail_process_batch again with the nextPageToken to process the next batch.";

const fn perm(action: &'static str, description: &'static str, level: Level) -> Permission {
    Permission {
        action,
        description,
        default_level: level,
        dangerous: false,
    }
}

const PERMISSIONS: &[Permission] = &[
    perm(
        "email_read",
        "Read Gmail messages, labels, and threads from your Google account",
        Level::Allow,
    ),
    perm(
        "email_send",
        "Send new emails and reply to threads from your Gmail account",
        Level::Ask,
    ),
    perm(
        "calendar_read",
        "Read Google Calendar events, schedules, and attendee info",
        Level::Allow,
    ),
    perm(
        "calendar_write",
        "Create, update, and RSVP to Google Calendar events on your behalf",
        Level::Ask,
    ),
    perm(
        "docs_read",
        "Read content from your Google Docs and Google Sheets",
        Level::Allow,
    ),
    perm(
        "docs_write",
        "Create and edit Google Docs and Sheets in your Google Drive",
        Level::Ask,
    ),
    perm(
        "drive_read",
        "List, search, and download files from your Google Drive",
        Level::Allow,
    ),
    perm(
        "drive_write",
        "Upload and organize files in your Google Drive",
        Level::Ask,
    ),
    perm(
        "contacts_read",
        "Read contact names, emails, and phone numbers from Google Contacts",
        Level::Allow,
    ),
    perm(
        "contacts_write",
        "Create and update entries in your Google Contacts",
        Level::Ask,
    ),
    perm(
        "tasks_read",
        "Read task lists and tasks from Google Tasks",
        Level::Allow,
    ),
    perm(
        "tasks_write",
        "Create, update, and complete tasks in Google Tasks",
        Level::Ask,
    ),
    Permission {
        action: "delete",
        description: "Permanently delete Gmail messages, calendar events, Drive files, or tasks",
        default_level: Level::Ask,
        dangerous: true,
    },
];

/// `readsAreUntrusted`: a `*_read` call's result reaches the model inside the
/// untrusted envelope with this source.
#[must_use]
pub fn untrusted_source(permission_action: &str) -> Option<String> {
    permission_action
        .ends_with("_read")
        .then(|| format!("{ID}:{permission_action}"))
}

type Param = (
    &'static str,
    &'static str,
    &'static str,
    bool,
    Option<Value>,
);

fn s(name: &'static str, description: &'static str, required: bool) -> Param {
    (name, "string", description, required, None)
}

fn sd(name: &'static str, description: &'static str, default: &'static str) -> Param {
    (name, "string", description, false, Some(default.into()))
}

fn n(name: &'static str, description: &'static str, default: i64) -> Param {
    (name, "number", description, false, Some(default.into()))
}

fn h(
    name: &'static str,
    description: &'static str,
    params: &[Param],
    action: &'static str,
) -> Handler {
    Handler {
        name,
        description,
        parameters: parameter_schema(params),
        permission_action: action,
    }
}

#[allow(clippy::too_many_lines)] // the 36 declarations, in Node's order
fn handlers() -> Vec<Handler> {
    const CAL: &str = "Calendar ID (use \"primary\" for the main calendar)";
    const PAGE: &str = "Page token from a previous response to fetch the next page of results";
    const TZ: &str = "Time zone (e.g. \"America/New_York\")";
    const RANGE: &str = "A1 notation range (e.g. \"Sheet1!A1:D10\")";
    let cal = || sd("calendarId", CAL, "primary");
    vec![
        // Gmail
        h(
            "gmail_list",
            "List recent emails from your Gmail inbox. Supports pagination via page_token.",
            &[
                n(
                    "limit",
                    "Maximum number of messages to return (default 10)",
                    10,
                ),
                s("page_token", PAGE, false),
            ],
            "email_read",
        ),
        h(
            "gmail_search",
            "Search Gmail messages using a query string (same syntax as Gmail search bar). Supports pagination via page_token.",
            &[
                s(
                    "query",
                    "Gmail search query (e.g. \"from:user@example.com subject:meeting\")",
                    true,
                ),
                n("limit", "Maximum number of results (default 10)", 10),
                s("page_token", PAGE, false),
            ],
            "email_read",
        ),
        h(
            "gmail_read",
            "Read the full content of an email message by ID",
            &[s("id", "The message ID to read", true)],
            "email_read",
        ),
        h(
            "gmail_send",
            "Send a new email via Gmail",
            &[
                s("to", "Recipient email address", true),
                s("subject", "Email subject", true),
                s("body", "Plain text email body", true),
            ],
            "email_send",
        ),
        h(
            "gmail_reply",
            "Reply to an existing email thread",
            &[
                s("to", "Recipient email address", true),
                s("subject", "Email subject (typically \"Re: ...\")", true),
                s("body", "Plain text reply body", true),
                s("threadId", "Thread ID to reply to", true),
                s(
                    "inReplyTo",
                    "Message-ID header of the message being replied to",
                    true,
                ),
            ],
            "email_send",
        ),
        h("gmail_labels", "List all Gmail labels", &[], "email_read"),
        h(
            "gmail_label",
            "Add or remove labels from a message",
            &[
                s("id", "Message ID", true),
                s("addLabelIds", "Comma-separated label IDs to add", false),
                s(
                    "removeLabelIds",
                    "Comma-separated label IDs to remove",
                    false,
                ),
            ],
            // Node's choice: labelling is gated as a read.
            "email_read",
        ),
        h(
            "gmail_delete",
            "Move an email message to Trash",
            &[s("id", "Message ID to trash", true)],
            "delete",
        ),
        h(
            "gmail_process_batch",
            "Fetch emails matching a query in batches and return structured summaries for processing. Use page_token from previous response to get the next batch.",
            &[
                s(
                    "query",
                    "Gmail search query (e.g. \"is:unread\", \"from:boss@company.com\")",
                    true,
                ),
                n("batch_size", "Number of emails per batch (default 10)", 10),
                s(
                    "page_token",
                    "Continuation token from previous batch response",
                    false,
                ),
            ],
            "email_read",
        ),
        // Calendar
        h(
            "calendar_list",
            "List all calendars for the authenticated user",
            &[],
            "calendar_read",
        ),
        h(
            "calendar_events",
            "List events from a calendar within a time range",
            &[
                cal(),
                s(
                    "start",
                    "Start time in ISO 8601 format (e.g. \"2025-01-01T00:00:00Z\")",
                    true,
                ),
                s("end", "End time in ISO 8601 format", true),
                n("limit", "Maximum number of events (default 25)", 25),
            ],
            "calendar_read",
        ),
        h(
            "calendar_event_get",
            "Get details of a specific calendar event",
            &[cal(), s("eventId", "Event ID", true)],
            "calendar_read",
        ),
        h(
            "calendar_event_create",
            "Create a new calendar event",
            &[
                cal(),
                s("summary", "Event title", true),
                s("description", "Event description", false),
                s("startDateTime", "Start time in ISO 8601 format", true),
                s("endDateTime", "End time in ISO 8601 format", true),
                sd("timeZone", TZ, "UTC"),
                s(
                    "attendees",
                    "Comma-separated list of attendee email addresses",
                    false,
                ),
                s("location", "Event location", false),
            ],
            "calendar_write",
        ),
        h(
            "calendar_event_update",
            "Update an existing calendar event (partial update)",
            &[
                cal(),
                s("eventId", "Event ID", true),
                s("summary", "New event title", false),
                s("description", "New event description", false),
                s("startDateTime", "New start time in ISO 8601 format", false),
                s("endDateTime", "New end time in ISO 8601 format", false),
                s("timeZone", TZ, false),
                s(
                    "attendees",
                    "Comma-separated list of attendee email addresses (replaces existing)",
                    false,
                ),
                s("location", "Event location", false),
            ],
            "calendar_write",
        ),
        h(
            "calendar_event_delete",
            "Delete a calendar event",
            &[cal(), s("eventId", "Event ID to delete", true)],
            "delete",
        ),
        // Drive
        h(
            "drive_list",
            "List files in Google Drive",
            &[
                n("limit", "Maximum number of files (default 20)", 20),
                sd(
                    "orderBy",
                    "Sort order (e.g. \"modifiedTime desc\", \"name\")",
                    "modifiedTime desc",
                ),
            ],
            "drive_read",
        ),
        h(
            "drive_search",
            "Search for files in Google Drive using a query",
            &[
                s(
                    "query",
                    "Drive search query (e.g. \"name contains 'report'\" or \"mimeType='application/pdf'\")",
                    true,
                ),
                n("limit", "Maximum number of results (default 20)", 20),
            ],
            "drive_read",
        ),
        h(
            "drive_download",
            "Download text content of a file from Google Drive",
            &[s("id", "File ID to download", true)],
            "drive_read",
        ),
        h(
            "drive_upload",
            "Upload a text file to Google Drive",
            &[
                s("name", "File name", true),
                s("content", "Text content to upload", true),
                sd(
                    "mimeType",
                    "MIME type of the file (default \"text/plain\")",
                    "text/plain",
                ),
                s("folderId", "Parent folder ID to upload into", false),
            ],
            "drive_write",
        ),
        h(
            "drive_delete",
            "Delete a file from Google Drive",
            &[s("id", "File ID to delete", true)],
            "delete",
        ),
        // Sheets
        h(
            "sheets_read",
            "Read values from a Google Sheets range",
            &[s("id", "Spreadsheet ID", true), s("range", RANGE, true)],
            "docs_read",
        ),
        h(
            "sheets_write",
            "Write values to a Google Sheets range",
            &[
                s("id", "Spreadsheet ID", true),
                s("range", RANGE, true),
                s(
                    "values",
                    "JSON stringified 2D array of values (e.g. '[[\"A\",\"B\"],[\"C\",\"D\"]]')",
                    true,
                ),
            ],
            "docs_write",
        ),
        h(
            "sheets_create",
            "Create a new Google Spreadsheet",
            &[s("title", "Spreadsheet title", true)],
            "docs_write",
        ),
        h(
            "sheets_info",
            "Get spreadsheet metadata (title, sheet names, etc.)",
            &[s("id", "Spreadsheet ID", true)],
            "docs_read",
        ),
        // Docs
        h(
            "docs_read",
            "Read a Google Doc by ID (returns full document structure)",
            &[s("id", "Document ID", true)],
            "docs_read",
        ),
        h(
            "docs_create",
            "Create a new Google Doc",
            &[s("title", "Document title", true)],
            "docs_write",
        ),
        h(
            "docs_update",
            "Insert text into a Google Doc at a given index",
            &[
                s("id", "Document ID", true),
                s("text", "Text to insert", true),
                n(
                    "index",
                    "Character index to insert at (1 = beginning of document)",
                    1,
                ),
            ],
            "docs_write",
        ),
        // Contacts
        h(
            "contacts_list",
            "List contacts from Google Contacts",
            &[n("limit", "Maximum number of contacts (default 25)", 25)],
            "contacts_read",
        ),
        h(
            "contacts_search",
            "Search contacts by name or email",
            &[s(
                "query",
                "Search query (name, email, or phone number)",
                true,
            )],
            "contacts_read",
        ),
        h(
            "contacts_get",
            "Get detailed information about a specific contact",
            &[s(
                "resourceName",
                "Contact resource name (e.g. \"people/c1234567890\")",
                true,
            )],
            "contacts_read",
        ),
        h(
            "contacts_create",
            "Create a new contact in Google Contacts",
            &[
                s("givenName", "First name", true),
                s("familyName", "Last name", false),
                s("email", "Email address", false),
                s("phone", "Phone number", false),
            ],
            "contacts_write",
        ),
        // Tasks
        h(
            "tasks_lists",
            "List all Google Tasks task lists",
            &[],
            "tasks_read",
        ),
        h(
            "tasks_list",
            "List tasks in a specific task list",
            &[
                s(
                    "listId",
                    "Task list ID (use tasks_lists to find available lists)",
                    true,
                ),
                n("limit", "Maximum number of tasks (default 25)", 25),
            ],
            "tasks_read",
        ),
        h(
            "tasks_get",
            "Get details of a specific task",
            &[
                s("listId", "Task list ID", true),
                s("taskId", "Task ID", true),
            ],
            "tasks_read",
        ),
        h(
            "tasks_create",
            "Create a new task in a task list",
            &[
                s("listId", "Task list ID", true),
                s("title", "Task title", true),
                s("notes", "Task notes/description", false),
                s(
                    "due",
                    "Due date in ISO 8601 format (e.g. \"2025-06-15T00:00:00Z\")",
                    false,
                ),
            ],
            "tasks_write",
        ),
        h(
            "tasks_complete",
            "Mark a task as completed",
            &[
                s("listId", "Task list ID", true),
                s("taskId", "Task ID to mark as completed", true),
            ],
            "tasks_write",
        ),
    ]
}

/// The `google-workspace` tool group.
pub struct GoogleWorkspace<T> {
    tokens: T,
    root: String,
    client: reqwest::Client,
    handlers: Vec<Handler>,
}

/// A Gmail list mapping failure: `Sync` is thrown before the callback's first
/// `await` and therefore rejects `Promise.all` before any network failure.
enum MapError {
    Sync(String),
    Async(ToolError),
}

impl<T: OAuthTokens> GoogleWorkspace<T> {
    /// Against the real Google APIs.
    #[must_use]
    pub fn new(tokens: T) -> Self {
        Self::with_root(tokens, GOOGLE_ROOT)
    }

    /// With another URL prefix (a test's fake, ending in `/`): requests go to
    /// `<root><host>/<path>`.
    #[must_use]
    pub fn with_root(tokens: T, root: &str) -> Self {
        Self {
            tokens,
            root: root.to_owned(),
            client: reqwest::Client::new(),
            handlers: handlers(),
        }
    }

    async fn token(&self, ctx: &ToolContext) -> Result<String, ToolError> {
        self.tokens
            .valid_token(&ctx.user_id, "google")
            .await
            .map_err(ToolError::Failed)?
            // Node's `if (!token)` also rejects an empty string.
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ToolError::Failed(NOT_CONNECTED.into()))
    }

    /// `googleApi(userId, method, url, body)`; `url` is `host/path`.
    async fn api(
        &self,
        ctx: &ToolContext,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<Value, ToolError> {
        let token = self.token(ctx).await?;
        let mut req = self
            .client
            .request(method, format!("{}{url}", self.root))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(CONTENT_TYPE, "application/json")
            .timeout(TIMEOUT);
        if let Some(b) = body {
            req = req.body(js::stringify(&b));
        }
        let resp = ok_or_api_error(req.send().await.map_err(fetch_error)?, API).await?;
        if resp.status().as_u16() == 204 {
            return Ok(json!({ "success": true }));
        }
        json_body(resp).await
    }

    async fn get(&self, ctx: &ToolContext, url: &str) -> Result<Value, ToolError> {
        self.api(ctx, Method::GET, url, None).await
    }

    #[allow(clippy::too_many_lines)] // one arm per handler, in Node's order
    async fn exec(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let a = |k: &str| str_arg(args, k);
        let enc = |k: &str| js::encode_uri_component(&str_arg(args, k));
        let cal = || js::encode_uri_component(&js_string(&or(args, "calendarId", "primary")));
        match name {
            "gmail_list" | "gmail_search" | "gmail_process_batch" => {
                self.gmail_listing(name, args, ctx).await
            }
            "gmail_read" => {
                self.get(ctx, &format!("{GMAIL}/messages/{}?format=full", a("id")))
                    .await
            }
            "gmail_send" | "gmail_reply" => {
                let mut lines = vec![
                    format!("To: {}", a("to")),
                    format!("Subject: {}", a("subject")),
                    "Content-Type: text/plain; charset=utf-8".into(),
                    String::new(),
                ];
                let reply = name == "gmail_reply";
                if reply && truthy(args.get("inReplyTo")) {
                    lines.insert(1, format!("In-Reply-To: {}", a("inReplyTo")));
                }
                lines.push(a("body"));
                let mut body = Map::new();
                body.insert(
                    "raw".into(),
                    URL_SAFE_NO_PAD.encode(lines.join("\r\n")).into(),
                );
                if reply {
                    body.insert("threadId".into(), raw(args, "threadId"));
                }
                let url = format!("{GMAIL}/messages/send");
                self.api(ctx, Method::POST, &url, Some(Value::Object(body)))
                    .await
            }
            "gmail_labels" => self.get(ctx, &format!("{GMAIL}/labels")).await,
            "gmail_label" => {
                let mut body = Map::new();
                for k in ["addLabelIds", "removeLabelIds"] {
                    if truthy(args.get(k)) {
                        body.insert(k.into(), split_list(args, k, |t| t.into())?);
                    }
                }
                let url = format!("{GMAIL}/messages/{}/modify", a("id"));
                self.api(ctx, Method::POST, &url, Some(Value::Object(body)))
                    .await
            }
            "gmail_delete" => {
                let url = format!("{GMAIL}/messages/{}/trash", a("id"));
                self.api(ctx, Method::POST, &url, None).await
            }
            "calendar_list" => {
                self.get(ctx, &format!("{CALENDAR}/users/me/calendarList"))
                    .await
            }
            "calendar_events" => {
                let url = format!(
                    "{CALENDAR}/calendars/{}/events?timeMin={}&timeMax={}&maxResults={}&singleEvents=true&orderBy=startTime",
                    cal(),
                    enc("start"),
                    enc("end"),
                    js_string(&or(args, "limit", 25))
                );
                self.get(ctx, &url).await
            }
            "calendar_event_get" => {
                let url = format!("{CALENDAR}/calendars/{}/events/{}", cal(), a("eventId"));
                self.get(ctx, &url).await
            }
            "calendar_event_create" => {
                let tz = or(args, "timeZone", "UTC");
                let mut event = Map::new();
                event.insert("summary".into(), raw(args, "summary"));
                event.insert(
                    "start".into(),
                    json!({ "dateTime": raw(args, "startDateTime"), "timeZone": tz }),
                );
                event.insert(
                    "end".into(),
                    json!({ "dateTime": raw(args, "endDateTime"), "timeZone": tz }),
                );
                for k in ["description", "location"] {
                    if truthy(args.get(k)) {
                        event.insert(k.into(), raw(args, k));
                    }
                }
                if truthy(args.get("attendees")) {
                    event.insert("attendees".into(), attendees(args)?);
                }
                let url = format!("{CALENDAR}/calendars/{}/events", cal());
                self.api(ctx, Method::POST, &url, Some(Value::Object(event)))
                    .await
            }
            "calendar_event_update" => {
                let mut patch = Map::new();
                for k in ["summary", "description", "location"] {
                    if truthy(args.get(k)) {
                        patch.insert(k.into(), raw(args, k));
                    }
                }
                for (key, arg) in [("start", "startDateTime"), ("end", "endDateTime")] {
                    if truthy(args.get(arg)) {
                        let tz = or(args, "timeZone", "UTC");
                        patch.insert(
                            key.into(),
                            json!({ "dateTime": raw(args, arg), "timeZone": tz }),
                        );
                    }
                }
                if truthy(args.get("attendees")) {
                    patch.insert("attendees".into(), attendees(args)?);
                }
                let url = format!("{CALENDAR}/calendars/{}/events/{}", cal(), a("eventId"));
                self.api(ctx, Method::PATCH, &url, Some(Value::Object(patch)))
                    .await
            }
            "calendar_event_delete" => {
                let url = format!("{CALENDAR}/calendars/{}/events/{}", cal(), a("eventId"));
                self.api(ctx, Method::DELETE, &url, None).await
            }
            "drive_list" => {
                let url = format!(
                    "{DRIVE}/files?pageSize={}&orderBy={}&fields={}",
                    js_string(&or(args, "limit", 20)),
                    js::encode_uri_component(&js_string(&or(args, "orderBy", "modifiedTime desc"))),
                    js::encode_uri_component(
                        "files(id,name,mimeType,size,modifiedTime,webViewLink)"
                    )
                );
                self.get(ctx, &url).await
            }
            "drive_search" => {
                let url = format!(
                    "{DRIVE}/files?q={}&pageSize={}&fields={}",
                    enc("query"),
                    js_string(&or(args, "limit", 20)),
                    js::encode_uri_component(
                        "files(id,name,mimeType,size,modifiedTime,webViewLink)"
                    )
                );
                self.get(ctx, &url).await
            }
            "drive_download" => {
                let url = format!("{DRIVE}/files/{}?alt=media", a("id"));
                Ok(json!({ "content": self.get(ctx, &url).await? }))
            }
            "drive_upload" => self.upload(args, ctx).await,
            "drive_delete" => {
                let url = format!("{DRIVE}/files/{}", a("id"));
                self.api(ctx, Method::DELETE, &url, None).await
            }
            "sheets_read" => {
                let url = format!("{SHEETS}/spreadsheets/{}/values/{}", a("id"), enc("range"));
                self.get(ctx, &url).await
            }
            "sheets_write" => {
                let range = enc("range");
                // `JSON.parse(args.values)` coerces with `String(v)` first.
                // ponytail: serde rejects lone-surrogate escapes JSON.parse accepts; port V8's parser if a sheet needs them.
                let values = serde_json::from_str::<Value>(&a("values"))
                    .map(js::normalize)
                    .map_err(|_| ToolError::Failed("Invalid values format. Must be a JSON-stringified 2D array, e.g. '[[\"A\",\"B\"],[\"C\",\"D\"]]'".into()))?;
                let url = format!(
                    "{SHEETS}/spreadsheets/{}/values/{range}?valueInputOption=USER_ENTERED",
                    a("id")
                );
                self.api(ctx, Method::PUT, &url, Some(json!({ "values": values })))
                    .await
            }
            "sheets_create" => {
                let body = json!({ "properties": { "title": raw(args, "title") } });
                let url = format!("{SHEETS}/spreadsheets");
                self.api(ctx, Method::POST, &url, Some(body)).await
            }
            "sheets_info" => {
                let url = format!(
                    "{SHEETS}/spreadsheets/{}?fields={}",
                    a("id"),
                    js::encode_uri_component("properties,sheets.properties")
                );
                self.get(ctx, &url).await
            }
            "docs_read" => {
                self.get(ctx, &format!("{DOCS}/documents/{}", a("id")))
                    .await
            }
            "docs_create" => {
                let body = json!({ "title": raw(args, "title") });
                let url = format!("{DOCS}/documents");
                self.api(ctx, Method::POST, &url, Some(body)).await
            }
            "docs_update" => {
                let body = json!({ "requests": [{ "insertText": {
                    "text": raw(args, "text"),
                    "location": { "index": or(args, "index", 1) },
                } }] });
                let url = format!("{DOCS}/documents/{}:batchUpdate", a("id"));
                self.api(ctx, Method::POST, &url, Some(body)).await
            }
            "contacts_list" => {
                let url = format!(
                    "{PEOPLE}/people/me/connections?personFields={}&pageSize={}",
                    js::encode_uri_component("names,emailAddresses,phoneNumbers"),
                    js_string(&or(args, "limit", 25))
                );
                self.get(ctx, &url).await
            }
            "contacts_search" => {
                let url = format!(
                    "{PEOPLE}/people:searchContacts?query={}&readMask={}",
                    enc("query"),
                    js::encode_uri_component("names,emailAddresses,phoneNumbers")
                );
                self.get(ctx, &url).await
            }
            "contacts_get" => {
                let url = format!(
                    "{PEOPLE}/{}?personFields={}",
                    a("resourceName"),
                    js::encode_uri_component(
                        "names,emailAddresses,phoneNumbers,organizations,addresses"
                    )
                );
                self.get(ctx, &url).await
            }
            "contacts_create" => {
                let mut person = Map::new();
                person.insert("givenName".into(), raw(args, "givenName"));
                if truthy(args.get("familyName")) {
                    person.insert("familyName".into(), raw(args, "familyName"));
                }
                let mut contact = Map::new();
                contact.insert("names".into(), json!([person]));
                if truthy(args.get("email")) {
                    contact.insert(
                        "emailAddresses".into(),
                        json!([{ "value": raw(args, "email") }]),
                    );
                }
                if truthy(args.get("phone")) {
                    contact.insert(
                        "phoneNumbers".into(),
                        json!([{ "value": raw(args, "phone") }]),
                    );
                }
                let url = format!("{PEOPLE}/people:createContact");
                self.api(ctx, Method::POST, &url, Some(Value::Object(contact)))
                    .await
            }
            "tasks_lists" => self.get(ctx, &format!("{TASKS}/users/@me/lists")).await,
            "tasks_list" => {
                let url = format!(
                    "{TASKS}/lists/{}/tasks?maxResults={}",
                    a("listId"),
                    js_string(&or(args, "limit", 25))
                );
                self.get(ctx, &url).await
            }
            "tasks_get" => {
                let url = format!("{TASKS}/lists/{}/tasks/{}", a("listId"), a("taskId"));
                self.get(ctx, &url).await
            }
            "tasks_create" => {
                let mut task = Map::new();
                task.insert("title".into(), raw(args, "title"));
                for k in ["notes", "due"] {
                    if truthy(args.get(k)) {
                        task.insert(k.into(), raw(args, k));
                    }
                }
                let url = format!("{TASKS}/lists/{}/tasks", a("listId"));
                self.api(ctx, Method::POST, &url, Some(Value::Object(task)))
                    .await
            }
            "tasks_complete" => {
                let url = format!("{TASKS}/lists/{}/tasks/{}", a("listId"), a("taskId"));
                self.api(
                    ctx,
                    Method::PATCH,
                    &url,
                    Some(json!({ "status": "completed" })),
                )
                .await
            }
            _ => Err(ToolError::Failed(format!("Unknown function {name}"))),
        }
    }

    /// `drive_upload`: one multipart/related POST with its own token check.
    async fn upload(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let token = self.token(ctx).await?;
        let mime = or(args, "mimeType", "text/plain");
        let mut metadata = Map::new();
        metadata.insert("name".into(), raw(args, "name"));
        metadata.insert("mimeType".into(), mime.clone());
        if truthy(args.get("folderId")) {
            metadata.insert("parents".into(), json!([raw(args, "folderId")]));
        }
        let body = [
            format!("--{BOUNDARY}"),
            "Content-Type: application/json; charset=UTF-8".into(),
            String::new(),
            js::stringify(&Value::Object(metadata)),
            format!("--{BOUNDARY}"),
            format!("Content-Type: {}", js_string(&mime)),
            String::new(),
            str_arg(args, "content"),
            format!("--{BOUNDARY}--"),
        ]
        .join("\r\n");
        let req = self
            .client
            .post(format!(
                "{}{DRIVE_UPLOAD}/files?uploadType=multipart",
                self.root
            ))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(
                CONTENT_TYPE,
                format!("multipart/related; boundary={BOUNDARY}"),
            )
            .timeout(TIMEOUT)
            .body(body);
        let resp = ok_or_api_error(req.send().await.map_err(fetch_error)?, API).await?;
        json_body(resp).await
    }

    /// `gmail_list`, `gmail_search` and `gmail_process_batch`: one list page,
    /// then each message's metadata, concurrently as `Promise.all`.
    async fn gmail_listing(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let batch = name == "gmail_process_batch";
        let limit = or(args, if batch { "batch_size" } else { "limit" }, 10);
        let mut url = if name == "gmail_list" {
            format!("{GMAIL}/messages?maxResults={}", js_string(&limit))
        } else {
            format!(
                "{GMAIL}/messages?q={}&maxResults={}",
                js::encode_uri_component(&str_arg(args, "query")),
                js_string(&limit)
            )
        };
        if truthy(args.get("page_token")) {
            url.push_str("&pageToken=");
            url.push_str(&js::encode_uri_component(&str_arg(args, "page_token")));
        }
        let list = self.get(ctx, &url).await?;
        if list.is_null() {
            return Err(ToolError::Failed(
                "Cannot read properties of null (reading 'messages')".into(),
            ));
        }
        let messages = match get(Some(&list), "messages") {
            Some(m) if !truthy(Some(m)) => None,
            None => None,
            Some(Value::Array(m)) if m.is_empty() => None,
            Some(Value::Array(m)) => Some(m.clone()),
            // `.length !== 0` (or `undefined`), then `.map` of a non-array.
            Some(_) => {
                return Err(ToolError::Failed(
                    "listResult.messages.map is not a function".into(),
                ));
            }
        };
        let Some(messages) = messages else {
            return Ok(match name {
                "gmail_list" => json!({ "messages": [] }),
                "gmail_search" => json!({ "messages": [], "resultSizeEstimate": 0 }),
                _ => json!({
                    "emails": [],
                    "totalInBatch": 0,
                    "hasMore": false,
                    "message": "No emails matching the query.",
                }),
            });
        };
        let labels = if batch { "labels" } else { "labelIds" };
        let entries = join_all(messages.iter().map(|msg| async move {
            let id = get(Some(msg), "id");
            if msg.is_null() {
                return Err(MapError::Sync(
                    "Cannot read properties of null (reading 'id')".into(),
                ));
            }
            let url = format!("{GMAIL}/messages/{}{METADATA}", js_template(id));
            let detail = self.get(ctx, &url).await.map_err(MapError::Async)?;
            summarize(&detail, labels).map_err(|e| MapError::Async(ToolError::Failed(e)))
        }))
        .await;
        let mut items = Vec::with_capacity(entries.len());
        let mut first_async = None;
        for (msg, entry) in messages.iter().zip(entries) {
            match entry {
                Ok(v) => items.push(v),
                Err(MapError::Sync(e)) => return Err(ToolError::Failed(e)),
                Err(MapError::Async(_)) if batch => {
                    let mut fallback = Map::new();
                    for k in ["id", "threadId"] {
                        if let Some(v) = get(Some(msg), k) {
                            fallback.insert(k.into(), v.clone());
                        }
                    }
                    fallback.insert("error".into(), "Failed to fetch email details".into());
                    items.push(Value::Object(fallback));
                }
                // ponytail: two failing details race in Node; the first by index wins here.
                Err(MapError::Async(e)) => {
                    first_async.get_or_insert(e);
                }
            }
        }
        if let Some(e) = first_async {
            return Err(e);
        }
        let next = get(Some(&list), "nextPageToken");
        let mut out = Map::new();
        if batch {
            let total = items.len();
            out.insert("emails".into(), Value::Array(items));
            out.insert("totalInBatch".into(), total.into());
            out.insert("hasMore".into(), truthy(next).into());
        } else {
            out.insert("messages".into(), Value::Array(items));
        }
        if let Some(next) = next {
            out.insert("nextPageToken".into(), next.clone());
        }
        if batch {
            out.insert("instruction".into(), BATCH_INSTRUCTION.into());
        }
        Ok(Value::Object(out))
    }
}

impl<T: OAuthTokens> ToolGroup for GoogleWorkspace<T> {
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

/// `v?.[k]` over JSON objects.
fn get<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(Value::as_object).and_then(|o| o.get(k))
}

/// `(args[k] as string) || default`.
fn or(args: &Map<String, Value>, k: &str, default: impl Into<Value>) -> Value {
    args.get(k)
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| default.into())
}

/// `args[k].split(',').map(s => f(s.trim()))` for a truthy `args[k]`.
fn split_list(
    args: &Map<String, Value>,
    k: &str,
    f: impl Fn(&str) -> Value,
) -> Result<Value, ToolError> {
    let Some(Value::String(list)) = args.get(k) else {
        return Err(ToolError::Failed(format!(
            "args.{k}.split is not a function"
        )));
    };
    Ok(Value::Array(
        list.split(',').map(|e| f(js::trim(e))).collect(),
    ))
}

fn attendees(args: &Map<String, Value>) -> Result<Value, ToolError> {
    split_list(args, "attendees", |e| json!({ "email": e }))
}

/// One metadata answer as a list entry; `Err` is the `TypeError` text Node's
/// mapping throws for that shape.
fn summarize(detail: &Value, labels_key: &str) -> Result<Value, String> {
    if detail.is_null() {
        return Err("Cannot read properties of null (reading 'payload')".into());
    }
    // ponytail: a `__proto__` header name would reparent Node's object; ignored here.
    let mut headers: Map<String, Value> = Map::new();
    if let Some(list) = get(get(Some(detail), "payload"), "headers").filter(|v| truthy(Some(v))) {
        let items = match list {
            Value::Array(items) => items.as_slice(),
            // A string iterates its characters, whose `.name` is undefined.
            Value::String(_) => {
                return Err("Cannot read properties of undefined (reading 'toLowerCase')".into());
            }
            _ => return Err("detail.payload.headers is not iterable".into()),
        };
        for item in items {
            if item.is_null() {
                return Err("Cannot read properties of null (reading 'name')".into());
            }
            let key = match get(Some(item), "name") {
                Some(Value::String(name)) => name.to_lowercase(),
                None => {
                    return Err(
                        "Cannot read properties of undefined (reading 'toLowerCase')".into(),
                    );
                }
                Some(Value::Null) => {
                    return Err("Cannot read properties of null (reading 'toLowerCase')".into());
                }
                Some(_) => return Err("h.name.toLowerCase is not a function".into()),
            };
            headers.insert(
                key,
                get(Some(item), "value").cloned().unwrap_or(Value::Null),
            );
        }
    }
    let header = |k: &str| {
        headers
            .get(k)
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::from(""))
    };
    let mut e = Map::new();
    for k in ["id", "threadId"] {
        if let Some(v) = get(Some(detail), k) {
            e.insert(k.into(), v.clone());
        }
    }
    for k in ["from", "to", "subject", "date"] {
        e.insert(k.into(), header(k));
    }
    if let Some(v) = get(Some(detail), "snippet") {
        e.insert("snippet".into(), v.clone());
    }
    if let Some(v) = get(Some(detail), "labelIds") {
        e.insert(labels_key.into(), v.clone());
    }
    Ok(Value::Object(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_entries_follow_node_mapping() {
        let d = json!({ "id": "m", "threadId": "t", "snippet": "s", "labelIds": ["INBOX"],
            "payload": { "headers": [{ "name": "From", "value": "a@x" }, { "name": "SUBJECT", "value": "" }, { "name": "To" }] } });
        assert_eq!(
            summarize(&d, "labels"),
            Ok(
                json!({ "id": "m", "threadId": "t", "from": "a@x", "to": "", "subject": "", "date": "", "snippet": "s", "labels": ["INBOX"] })
            )
        );
        assert!(summarize(&Value::Null, "labelIds").is_err());
        assert_eq!(
            summarize(&json!({ "payload": { "headers": { "a": 1 } } }), "x"),
            Err("detail.payload.headers is not iterable".into())
        );
        assert_eq!(
            summarize(&json!({ "payload": { "headers": [{ "name": 5 }] } }), "x"),
            Err("h.name.toLowerCase is not a function".into())
        );
        assert_eq!(handlers().len(), 36);
        assert_eq!(
            untrusted_source("docs_read").as_deref(),
            Some("google-workspace:docs_read")
        );
    }
}
