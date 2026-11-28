//! `microsoft365` (src/tools/microsoft365/*.ts): Outlook Mail, Calendar,
//! `OneDrive`, To Do and Contacts over Microsoft Graph.
//!
//! Every handler is one or two Graph calls with the user's delegated token.
//! The token comes from the install's OAuth manager ([`OAuthTokens`], Node's
//! `getOAuthManager().getValidToken(userId, 'microsoft')`), which is not
//! native yet: it owns the vault rows and the refresh. The Graph root is
//! configurable so a test can point it at a fake.
//!
//! JavaScript semantics kept: `??` defaults, truthiness, template-string
//! coercion of arguments into paths and query strings (`String(v)`), the
//! relational comparisons and `+` of `hasMore`/`nextSkip`, `JSON.stringify`
//! of request bodies and of a Graph error body.

use std::future::Future;
use std::time::Duration;

use futures_util::future::join_all;
use octipus_models::js;
use reqwest::Method;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Map, Value, json};

use crate::git::js_string;
use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

/// Node's fixed Graph root.
pub const GRAPH_ROOT: &str = "https://graph.microsoft.com/v1.0";
const ID: &str = "microsoft365";
/// `fetchWithTimeout`'s default.
const TIMEOUT: Duration = Duration::from_secs(30);
const NOT_CONNECTED: &str =
    "Microsoft 365 not connected. Connect your Microsoft account in Settings > Integrations.";
const BATCH_INSTRUCTION: &str = "Process each email and decide: reply, label, archive, delete, or skip. Use the mail tools directly for actions. Call mail_process_batch again with nextSkip to process the next batch.";

/// The OAuth manager's token lookup (`getValidToken(userId, provider)`).
pub trait OAuthTokens: Send + Sync {
    /// The provider's default account token, refreshed when about to expire;
    /// `None` when the user has not connected it (or the refresh failed).
    ///
    /// # Errors
    /// A failure Node's `getValidToken` throws (vault unreadable).
    fn valid_token(
        &self,
        user_id: &str,
        provider: &str,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;
}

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
        "Read Outlook emails, folders, and threads from your Microsoft 365 account",
        Level::Allow,
    ),
    perm(
        "email_send",
        "Send new emails and reply to threads from your Outlook account",
        Level::Ask,
    ),
    perm(
        "calendar_read",
        "Read calendar events, schedules, and attendee info from Outlook Calendar",
        Level::Allow,
    ),
    perm(
        "calendar_write",
        "Create, update, and RSVP to events in your Outlook Calendar",
        Level::Ask,
    ),
    perm(
        "drive_read",
        "List, search, and download files from your OneDrive",
        Level::Allow,
    ),
    perm(
        "drive_write",
        "Upload and organize files in your OneDrive",
        Level::Ask,
    ),
    perm(
        "tasks_read",
        "Read task lists and tasks from Microsoft To Do",
        Level::Allow,
    ),
    perm(
        "tasks_write",
        "Create, update, and complete tasks in Microsoft To Do",
        Level::Ask,
    ),
    perm(
        "contacts_read",
        "Read contact names, emails, and phone numbers from Outlook Contacts",
        Level::Allow,
    ),
    perm(
        "contacts_write",
        "Create and update entries in your Outlook Contacts",
        Level::Ask,
    ),
    Permission {
        action: "delete",
        description: "Permanently delete Outlook emails, calendar events, OneDrive files, or tasks",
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

fn n(name: &'static str, description: &'static str, default: Option<i64>) -> Param {
    (name, "number", description, false, default.map(Value::from))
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

#[allow(clippy::too_many_lines)] // the 29 declarations, in Node's order
fn handlers() -> Vec<Handler> {
    const LIMIT20: &str = "Maximum number of items to return (default 20)";
    let skip = n(
        "skip",
        "Number of emails to skip for pagination (use nextSkip from previous response)",
        None,
    );
    let mut todo_create = h(
        "todo_task_create",
        "Create a new task in a To Do list",
        &[
            s("listId", "The To Do list ID", true),
            s("title", "Task title", true),
            s("body", "Task body/description", false),
            s(
                "dueDateTime",
                "Due date and time (ISO 8601, e.g. 2025-06-15T09:00:00)",
                false,
            ),
            (
                "timeZone",
                "string",
                "Time zone for due date (e.g. UTC)",
                false,
                Some("UTC".into()),
            ),
            s("importance", "Task importance", false),
        ],
        "tasks_write",
    );
    todo_create.parameters["properties"]["importance"]["enum"] = json!(["low", "normal", "high"]);
    vec![
        h(
            "mail_list",
            "List recent emails from Outlook inbox. Supports pagination via skip parameter.",
            &[
                n(
                    "limit",
                    "Maximum number of emails to return (default 20)",
                    Some(20),
                ),
                skip.clone(),
            ],
            "email_read",
        ),
        h(
            "mail_search",
            "Search emails by keyword in Outlook. Supports pagination via skip parameter.",
            &[
                s("query", "Search query string", true),
                n("limit", "Maximum number of results (default 20)", Some(20)),
                skip.clone(),
            ],
            "email_read",
        ),
        h(
            "mail_read",
            "Read a specific email by ID",
            &[s("id", "The email message ID", true)],
            "email_read",
        ),
        h(
            "mail_send",
            "Send a new email via Outlook",
            &[
                s("to", "Recipient email address", true),
                s("subject", "Email subject", true),
                s("content", "Email body text", true),
            ],
            "email_send",
        ),
        h(
            "mail_reply",
            "Reply to an existing email",
            &[
                s("id", "The email message ID to reply to", true),
                s("comment", "Reply text", true),
            ],
            "email_send",
        ),
        h(
            "mail_folders",
            "List mail folders with message counts",
            &[],
            "email_read",
        ),
        h(
            "mail_delete",
            "Delete an email message by ID",
            &[s("id", "The email message ID to delete", true)],
            "delete",
        ),
        h(
            "mail_process_batch",
            "Fetch emails matching a search query in batches and return structured summaries for processing. Use nextSkip from previous response to get the next batch.",
            &[
                s(
                    "query",
                    "Search query (e.g. \"isRead eq false\", \"from:boss@company.com\")",
                    true,
                ),
                n(
                    "batch_size",
                    "Number of emails per batch (default 10)",
                    Some(10),
                ),
                n(
                    "skip",
                    "Number of emails to skip (continuation from previous batch)",
                    None,
                ),
            ],
            "email_read",
        ),
        h(
            "calendar_list",
            "List all calendars for the user",
            &[],
            "calendar_read",
        ),
        h(
            "calendar_events",
            "List events from a calendar (or default calendar)",
            &[
                s(
                    "calendarId",
                    "Calendar ID (omit for default calendar)",
                    false,
                ),
                n(
                    "limit",
                    "Maximum number of events to return (default 20)",
                    Some(20),
                ),
            ],
            "calendar_read",
        ),
        h(
            "calendar_event_get",
            "Get a specific calendar event by ID",
            &[s("id", "The event ID", true)],
            "calendar_read",
        ),
        h(
            "calendar_event_create",
            "Create a new calendar event",
            &[
                s(
                    "calendarId",
                    "Calendar ID (omit for default calendar)",
                    false,
                ),
                s("subject", "Event subject/title", true),
                s("description", "Event description", false),
                s(
                    "startDateTime",
                    "Start date and time (ISO 8601, e.g. 2025-06-15T09:00:00)",
                    true,
                ),
                s(
                    "endDateTime",
                    "End date and time (ISO 8601, e.g. 2025-06-15T10:00:00)",
                    true,
                ),
                (
                    "timeZone",
                    "string",
                    "Time zone (e.g. UTC, America/New_York)",
                    false,
                    Some("UTC".into()),
                ),
                s(
                    "attendees",
                    "Comma-separated list of attendee email addresses",
                    false,
                ),
            ],
            "calendar_write",
        ),
        h(
            "calendar_event_update",
            "Update an existing calendar event",
            &[
                s("id", "The event ID to update", true),
                s("subject", "New event subject/title", false),
                s("description", "New event description", false),
                s("startDateTime", "New start date and time (ISO 8601)", false),
                s("endDateTime", "New end date and time (ISO 8601)", false),
                s("timeZone", "Time zone (e.g. UTC, America/New_York)", false),
            ],
            "calendar_write",
        ),
        h(
            "calendar_event_delete",
            "Delete a calendar event by ID",
            &[s("id", "The event ID to delete", true)],
            "delete",
        ),
        h(
            "drive_list",
            "List files and folders in OneDrive root (or a folder)",
            &[n("limit", LIMIT20, Some(20))],
            "drive_read",
        ),
        h(
            "drive_search",
            "Search for files in OneDrive by name or content",
            &[
                s("query", "Search query", true),
                n("limit", "Maximum number of results (default 20)", Some(20)),
            ],
            "drive_read",
        ),
        h(
            "drive_download",
            "Download a file from OneDrive by item ID (returns text content)",
            &[s("id", "The OneDrive item ID", true)],
            "drive_read",
        ),
        h(
            "drive_upload",
            "Upload a small file to OneDrive by path",
            &[
                s(
                    "path",
                    "Destination path in OneDrive (e.g. Documents/notes.txt)",
                    true,
                ),
                s("content", "File content to upload", true),
            ],
            "drive_write",
        ),
        h(
            "drive_delete",
            "Delete a file or folder from OneDrive by item ID",
            &[s("id", "The OneDrive item ID to delete", true)],
            "delete",
        ),
        h(
            "todo_lists",
            "List all Microsoft To Do task lists",
            &[],
            "tasks_read",
        ),
        h(
            "todo_tasks",
            "List tasks in a Microsoft To Do list",
            &[
                s("listId", "The To Do list ID", true),
                n(
                    "limit",
                    "Maximum number of tasks to return (default 20)",
                    Some(20),
                ),
            ],
            "tasks_read",
        ),
        h(
            "todo_task_get",
            "Get a specific task from a To Do list",
            &[
                s("listId", "The To Do list ID", true),
                s("taskId", "The task ID", true),
            ],
            "tasks_read",
        ),
        todo_create,
        h(
            "todo_task_complete",
            "Mark a task as completed in a To Do list",
            &[
                s("listId", "The To Do list ID", true),
                s("taskId", "The task ID to complete", true),
            ],
            "tasks_write",
        ),
        h(
            "contacts_list",
            "List contacts from Microsoft 365",
            &[n(
                "limit",
                "Maximum number of contacts to return (default 20)",
                Some(20),
            )],
            "contacts_read",
        ),
        h(
            "contacts_search",
            "Search contacts by display name",
            &[
                s(
                    "query",
                    "Name to search for (matches start of display name)",
                    true,
                ),
                n("limit", "Maximum number of results (default 20)", Some(20)),
            ],
            "contacts_read",
        ),
        h(
            "contacts_get",
            "Get a specific contact by ID",
            &[s("id", "The contact ID", true)],
            "contacts_read",
        ),
        h(
            "contacts_create",
            "Create a new contact in Microsoft 365",
            &[
                s("givenName", "First name", true),
                s("surname", "Last name", false),
                s("email", "Email address", false),
                s("emailName", "Display name for the email address", false),
                s("businessPhone", "Business phone number", false),
            ],
            "contacts_write",
        ),
        h(
            "contacts_update",
            "Update an existing contact",
            &[
                s("id", "The contact ID to update", true),
                s("givenName", "Updated first name", false),
                s("surname", "Updated last name", false),
                s("email", "Updated email address", false),
                s(
                    "emailName",
                    "Updated display name for the email address",
                    false,
                ),
                s("businessPhone", "Updated business phone number", false),
                s("companyName", "Updated company name", false),
                s("jobTitle", "Updated job title", false),
            ],
            "contacts_write",
        ),
    ]
}

/// The `microsoft365` tool group over an OAuth token source.
pub struct Microsoft365<T> {
    tokens: T,
    root: String,
    client: reqwest::Client,
    handlers: Vec<Handler>,
}

impl<T: OAuthTokens> Microsoft365<T> {
    /// Against the real Graph ([`GRAPH_ROOT`]).
    #[must_use]
    pub fn new(tokens: T) -> Self {
        Self::with_root(tokens, GRAPH_ROOT)
    }

    /// Against another Graph root (a test's fake); no trailing slash.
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
            .valid_token(&ctx.user_id, "microsoft")
            .await
            .map_err(ToolError::Failed)?
            // Node's `if (!token)` also rejects an empty string.
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ToolError::Failed(NOT_CONNECTED.into()))
    }

    /// `graphApi(userId, method, path, body)`.
    async fn graph(
        &self,
        ctx: &ToolContext,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, ToolError> {
        let token = self.token(ctx).await?;
        let mut req = self
            .client
            .request(method, format!("{}{path}", self.root))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(CONTENT_TYPE, "application/json")
            .timeout(TIMEOUT);
        if let Some(b) = body {
            req = req.body(js::stringify(&b));
        }
        let resp = ok_or_graph_error(req.send().await.map_err(fetch_error)?).await?;
        if resp.status().as_u16() == 204 {
            return Ok(json!({ "success": true }));
        }
        json_body(resp).await
    }

    async fn get(&self, ctx: &ToolContext, path: &str) -> Result<Value, ToolError> {
        self.graph(ctx, Method::GET, path, None).await
    }

    #[allow(clippy::too_many_lines)] // one arm per handler, in Node's order
    async fn exec(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let a = |k: &str| str_arg(args, k);
        match name {
            "mail_list" => {
                let (limit, skip) = (or(args, "limit", 20), or(args, "skip", 0));
                let mut url = format!(
                    "/me/messages?$top={}&$select=id,subject,from,receivedDateTime,isRead,bodyPreview&$orderby=receivedDateTime desc",
                    js_string(&limit)
                );
                push_skip(&mut url, &skip);
                Ok(page(&self.get(ctx, &url).await?, &limit, &skip))
            }
            "mail_search" => {
                let (limit, skip) = (or(args, "limit", 20), or(args, "skip", 0));
                let mut url = format!(
                    "/me/messages?$search=\"{}\"&$top={}&$select=id,subject,from,receivedDateTime,isRead,bodyPreview",
                    js::encode_uri_component(&a("query")),
                    js_string(&limit)
                );
                push_skip(&mut url, &skip);
                Ok(page(&self.get(ctx, &url).await?, &limit, &skip))
            }
            "mail_read" => {
                let path = format!(
                    "/me/messages/{}?$select=id,subject,from,toRecipients,body,receivedDateTime",
                    a("id")
                );
                self.get(ctx, &path).await
            }
            "mail_send" => {
                let body = json!({ "message": {
                    "subject": raw(args, "subject"),
                    "body": { "contentType": "Text", "content": raw(args, "content") },
                    "toRecipients": [{ "emailAddress": { "address": raw(args, "to") } }],
                } });
                self.graph(ctx, Method::POST, "/me/sendMail", Some(body))
                    .await
            }
            "mail_reply" => {
                let path = format!("/me/messages/{}/reply", a("id"));
                let body = json!({ "comment": raw(args, "comment") });
                self.graph(ctx, Method::POST, &path, Some(body)).await
            }
            "mail_folders" => {
                self.get(
                    ctx,
                    "/me/mailFolders?$select=id,displayName,totalItemCount,unreadItemCount",
                )
                .await
            }
            "mail_delete" => {
                let path = format!("/me/messages/{}", a("id"));
                self.graph(ctx, Method::DELETE, &path, None).await
            }
            "mail_process_batch" => self.process_batch(args, ctx).await,
            "calendar_list" => {
                self.get(ctx, "/me/calendars?$select=id,name,color,isDefaultCalendar")
                    .await
            }
            "calendar_events" => {
                let limit = or(args, "limit", 20);
                let path = format!(
                    "{}?$top={}&$select=id,subject,start,end,location,organizer,isAllDay&$orderby=start/dateTime",
                    events_path(args),
                    js_string(&limit)
                );
                self.get(ctx, &path).await
            }
            "calendar_event_get" => {
                let path = format!(
                    "/me/events/{}?$select=id,subject,body,start,end,location,attendees,organizer",
                    a("id")
                );
                self.get(ctx, &path).await
            }
            "calendar_event_create" => {
                let tz = or(args, "timeZone", "UTC");
                let mut event = Map::new();
                event.insert("subject".into(), raw(args, "subject"));
                event.insert(
                    "start".into(),
                    json!({ "dateTime": raw(args, "startDateTime"), "timeZone": tz }),
                );
                event.insert(
                    "end".into(),
                    json!({ "dateTime": raw(args, "endDateTime"), "timeZone": tz }),
                );
                if truthy(args.get("description")) {
                    event.insert("body".into(), text_body(args, "description"));
                }
                if let Some(att) = args.get("attendees").filter(|v| truthy(Some(v))) {
                    let Value::String(att) = att else {
                        return Err(ToolError::Failed(
                            "args.attendees.split is not a function".into(),
                        ));
                    };
                    let list: Vec<Value> = att
                        .split(',')
                        .map(|e| json!({ "emailAddress": { "address": js::trim(e) }, "type": "required" }))
                        .collect();
                    event.insert("attendees".into(), Value::Array(list));
                }
                self.graph(
                    ctx,
                    Method::POST,
                    &events_path(args),
                    Some(Value::Object(event)),
                )
                .await
            }
            "calendar_event_update" => {
                let mut update = Map::new();
                if truthy(args.get("subject")) {
                    update.insert("subject".into(), raw(args, "subject"));
                }
                if truthy(args.get("description")) {
                    update.insert("body".into(), text_body(args, "description"));
                }
                for (key, arg) in [("start", "startDateTime"), ("end", "endDateTime")] {
                    if truthy(args.get(arg)) {
                        let tz = or(args, "timeZone", "UTC");
                        update.insert(
                            key.into(),
                            json!({ "dateTime": raw(args, arg), "timeZone": tz }),
                        );
                    }
                }
                let path = format!("/me/events/{}", a("id"));
                self.graph(ctx, Method::PATCH, &path, Some(Value::Object(update)))
                    .await
            }
            "calendar_event_delete" => {
                let path = format!("/me/events/{}", a("id"));
                self.graph(ctx, Method::DELETE, &path, None).await
            }
            "drive_list" => {
                let path = format!(
                    "/me/drive/root/children?$select=id,name,size,lastModifiedDateTime,webUrl,file,folder&$top={}",
                    js_string(&or(args, "limit", 20))
                );
                self.get(ctx, &path).await
            }
            "drive_search" => {
                let path = format!(
                    "/me/drive/root/search(q='{}')?$select=id,name,size,lastModifiedDateTime,webUrl&$top={}",
                    js::encode_uri_component(&a("query")),
                    js_string(&or(args, "limit", 20))
                );
                self.get(ctx, &path).await
            }
            "drive_download" => self.download(&a("id"), ctx).await,
            "drive_upload" => {
                let token = self.token(ctx).await?;
                let url = format!("{}/me/drive/root:/{}:/content", self.root, a("path"));
                let req = self
                    .client
                    .put(url)
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .header(CONTENT_TYPE, "text/plain")
                    .timeout(TIMEOUT)
                    .body(a("content"));
                let resp = ok_or_graph_error(req.send().await.map_err(fetch_error)?).await?;
                json_body(resp).await
            }
            "drive_delete" => {
                let path = format!("/me/drive/items/{}", a("id"));
                self.graph(ctx, Method::DELETE, &path, None).await
            }
            "todo_lists" => {
                self.get(ctx, "/me/todo/lists?$select=id,displayName,isOwner")
                    .await
            }
            "todo_tasks" => {
                let path = format!(
                    "/me/todo/lists/{}/tasks?$select=id,title,status,importance,dueDateTime,body&$top={}",
                    a("listId"),
                    js_string(&or(args, "limit", 20))
                );
                self.get(ctx, &path).await
            }
            "todo_task_get" => {
                let path = format!("/me/todo/lists/{}/tasks/{}", a("listId"), a("taskId"));
                self.get(ctx, &path).await
            }
            "todo_task_create" => {
                let mut task = Map::new();
                task.insert("title".into(), raw(args, "title"));
                if truthy(args.get("body")) {
                    task.insert(
                        "body".into(),
                        json!({ "content": raw(args, "body"), "contentType": "text" }),
                    );
                }
                if truthy(args.get("dueDateTime")) {
                    let tz = or(args, "timeZone", "UTC");
                    task.insert(
                        "dueDateTime".into(),
                        json!({ "dateTime": raw(args, "dueDateTime"), "timeZone": tz }),
                    );
                }
                if truthy(args.get("importance")) {
                    task.insert("importance".into(), raw(args, "importance"));
                }
                let path = format!("/me/todo/lists/{}/tasks", a("listId"));
                self.graph(ctx, Method::POST, &path, Some(Value::Object(task)))
                    .await
            }
            "todo_task_complete" => {
                let path = format!("/me/todo/lists/{}/tasks/{}", a("listId"), a("taskId"));
                self.graph(
                    ctx,
                    Method::PATCH,
                    &path,
                    Some(json!({ "status": "completed" })),
                )
                .await
            }
            "contacts_list" => {
                let path = format!(
                    "/me/contacts?$select=id,displayName,emailAddresses,businessPhones,companyName,jobTitle&$top={}",
                    js_string(&or(args, "limit", 20))
                );
                self.get(ctx, &path).await
            }
            "contacts_search" => {
                let path = format!(
                    "/me/contacts?$filter=startswith(displayName,'{}')&$select=id,displayName,emailAddresses,businessPhones,companyName,jobTitle&$top={}",
                    js::encode_uri_component(&a("query")),
                    js_string(&or(args, "limit", 20))
                );
                self.get(ctx, &path).await
            }
            "contacts_get" => {
                let path = format!("/me/contacts/{}", a("id"));
                self.get(ctx, &path).await
            }
            "contacts_create" => {
                let mut contact = Map::new();
                contact.insert("givenName".into(), raw(args, "givenName"));
                if truthy(args.get("surname")) {
                    contact.insert("surname".into(), raw(args, "surname"));
                }
                contact_details(&mut contact, args);
                self.graph(
                    ctx,
                    Method::POST,
                    "/me/contacts",
                    Some(Value::Object(contact)),
                )
                .await
            }
            "contacts_update" => {
                let mut update = Map::new();
                for k in ["givenName", "surname", "companyName", "jobTitle"] {
                    if truthy(args.get(k)) {
                        update.insert(k.into(), raw(args, k));
                    }
                }
                contact_details(&mut update, args);
                let path = format!("/me/contacts/{}", a("id"));
                self.graph(ctx, Method::PATCH, &path, Some(Value::Object(update)))
                    .await
            }
            _ => Err(ToolError::Failed(format!("Unknown function {name}"))),
        }
    }

    /// `drive_download`: the raw content, redirects followed, as text.
    async fn download(&self, id: &str, ctx: &ToolContext) -> Result<Value, ToolError> {
        let token = self.token(ctx).await?;
        let url = format!("{}/me/drive/items/{id}/content", self.root);
        let req = self
            .client
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .timeout(TIMEOUT);
        let resp = ok_or_graph_error(req.send().await.map_err(fetch_error)?).await?;
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = resp.bytes().await.map_err(fetch_error)?;
        Ok(json!({ "content": utf8_decode(&bytes), "contentType": content_type }))
    }

    /// `mail_process_batch`: one search page, then each message's details
    /// (concurrently, as `Promise.all`); a failed detail call is an entry
    /// with `error`, not a failed batch.
    async fn process_batch(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let (batch, skip) = (or(args, "batch_size", 10), or(args, "skip", 0));
        let mut url = format!(
            "/me/messages?$search=\"{}\"&$top={}&$select=id,subject,from,receivedDateTime,isRead,bodyPreview",
            js::encode_uri_component(&str_arg(args, "query")),
            js_string(&batch)
        );
        push_skip(&mut url, &skip);
        let list = self.get(ctx, &url).await?;
        let messages = value_or_empty(&list);
        if js_length(&messages) == Some(0) {
            return Ok(json!({
                "emails": [],
                "totalInBatch": 0,
                "hasMore": false,
                "message": "No emails matching the query.",
            }));
        }
        let Value::Array(messages) = messages else {
            return Err(ToolError::Failed("messages.map is not a function".into()));
        };
        let emails = join_all(messages.iter().map(|msg| self.batch_entry(msg, ctx))).await;
        let emails = emails.into_iter().collect::<Result<Vec<_>, _>>()?;
        let total = emails.len();
        let more = ge(messages.len(), &batch);
        let mut out = Map::new();
        out.insert("emails".into(), Value::Array(emails));
        out.insert("totalInBatch".into(), total.into());
        out.insert("hasMore".into(), more.into());
        if more {
            out.insert("nextSkip".into(), js_add(&skip, &batch));
        }
        out.insert("instruction".into(), BATCH_INSTRUCTION.into());
        Ok(Value::Object(out))
    }

    async fn batch_entry(&self, msg: &Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let field = |v: &Value, k: &str| v.as_object().and_then(|o| o.get(k)).cloned();
        if msg.is_null() {
            return Err(ToolError::Failed(
                "Cannot read properties of null (reading 'id')".into(),
            ));
        }
        let id = field(msg, "id");
        let path = format!(
            "/me/messages/{}?$select=id,subject,from,toRecipients,receivedDateTime,isRead,bodyPreview,categories",
            js_template(id.as_ref())
        );
        let summary = match self.get(ctx, &path).await {
            Ok(detail) => summarize_detail(&detail),
            Err(_) => None,
        };
        Ok(summary.unwrap_or_else(|| {
            let mut e = Map::new();
            if let Some(id) = id {
                e.insert("id".into(), id);
            }
            if let Some(subject) = field(msg, "subject") {
                e.insert("subject".into(), subject);
            }
            e.insert("error".into(), "Failed to fetch email details".into());
            Value::Object(e)
        }))
    }
}

/// `v?.[k]` over JSON.
fn get<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(Value::as_object).and_then(|o| o.get(k))
}

/// One detail answer as the batch's entry; `None` where Node's mapping
/// throws a `TypeError` (and the entry becomes an error entry).
fn summarize_detail(detail: &Value) -> Option<Value> {
    if detail.is_null() {
        return None;
    }
    let or_empty = |v: Option<&Value>| match v {
        Some(x) if truthy(Some(x)) => x.clone(),
        _ => Value::from(""),
    };
    let from = get(Some(detail), "from");
    let to = match get(Some(detail), "toRecipients") {
        None | Some(Value::Null) => Value::Array(Vec::new()),
        Some(Value::Array(rs)) => {
            let mut to = Vec::new();
            for r in rs {
                if r.is_null() {
                    return None;
                }
                if let Some(addr) =
                    get(get(Some(r), "emailAddress"), "address").filter(|a| truthy(Some(a)))
                {
                    to.push(addr.clone());
                }
            }
            Value::Array(to)
        }
        Some(_) => return None,
    };
    let mut e = Map::new();
    if let Some(id) = get(Some(detail), "id") {
        e.insert("id".into(), id.clone());
    }
    e.insert(
        "from".into(),
        or_empty(get(get(from, "emailAddress"), "address")),
    );
    e.insert(
        "fromName".into(),
        or_empty(get(get(from, "emailAddress"), "name")),
    );
    e.insert("to".into(), to);
    e.insert("subject".into(), or_empty(get(Some(detail), "subject")));
    e.insert(
        "date".into(),
        or_empty(get(Some(detail), "receivedDateTime")),
    );
    e.insert("snippet".into(), or_empty(get(Some(detail), "bodyPreview")));
    if let Some(read) = get(Some(detail), "isRead") {
        e.insert("isRead".into(), read.clone());
    }
    let categories = get(Some(detail), "categories")
        .filter(|c| truthy(Some(c)))
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    e.insert("categories".into(), categories);
    Some(Value::Object(e))
}

impl<T: OAuthTokens> ToolGroup for Microsoft365<T> {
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

/// `args[k]` with `undefined` kept as an absent key (`JSON.stringify` drops it).
pub(crate) fn raw(args: &Map<String, Value>, k: &str) -> Value {
    args.get(k).cloned().unwrap_or(Value::Null)
}

/// `args[k] ?? default`.
fn or(args: &Map<String, Value>, k: &str, default: impl Into<Value>) -> Value {
    args.get(k)
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| default.into())
}

/// `${args[k]}` for a required argument.
pub(crate) fn str_arg(args: &Map<String, Value>, k: &str) -> String {
    js_template(args.get(k))
}

/// A template literal's `String(v)` (`undefined` for a missing value).
pub(crate) fn js_template(v: Option<&Value>) -> String {
    v.map_or_else(|| "undefined".into(), js_string)
}

fn text_body(args: &Map<String, Value>, k: &str) -> Value {
    json!({ "contentType": "Text", "content": raw(args, k) })
}

fn events_path(args: &Map<String, Value>) -> String {
    if truthy(args.get("calendarId")) {
        format!("/me/calendars/{}/events", str_arg(args, "calendarId"))
    } else {
        "/me/events".into()
    }
}

/// `emailAddresses` and `businessPhones` of a contact create/update.
fn contact_details(contact: &mut Map<String, Value>, args: &Map<String, Value>) {
    if truthy(args.get("email")) {
        let name = or(args, "emailName", raw(args, "email"));
        contact.insert(
            "emailAddresses".into(),
            json!([{ "address": raw(args, "email"), "name": name }]),
        );
    }
    if truthy(args.get("businessPhone")) {
        contact.insert("businessPhones".into(), json!([raw(args, "businessPhone")]));
    }
}

fn push_skip(url: &mut String, skip: &Value) {
    if to_number(skip) > 0.0 {
        url.push_str("&$skip=");
        url.push_str(&js_string(skip));
    }
}

/// `result?.value || []`.
fn value_or_empty(result: &Value) -> Value {
    result
        .get("value")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()))
}

/// `.length` of a value (`None` = `undefined`).
fn js_length(v: &Value) -> Option<usize> {
    match v {
        Value::Array(a) => Some(a.len()),
        Value::String(s) => Some(js::utf16_len(s)),
        _ => None,
    }
}

/// `length >= limit` with JavaScript's relational coercion.
#[allow(clippy::cast_precision_loss)] // lengths are far below 2^53
fn ge(len: usize, limit: &Value) -> bool {
    len as f64 >= to_number(limit)
}

/// `{ emails, hasMore, nextSkip }` of a list or search page.
fn page(result: &Value, limit: &Value, skip: &Value) -> Value {
    let emails = value_or_empty(result);
    let more = js_length(&emails).is_some_and(|n| ge(n, limit));
    let mut out = Map::new();
    out.insert("emails".into(), emails);
    out.insert("hasMore".into(), more.into());
    if more {
        out.insert("nextSkip".into(), js_add(skip, limit));
    }
    Value::Object(out)
}

/// `Number(v)` after `ToPrimitive`.
fn to_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        Value::String(_) | Value::Array(_) => {
            js::string_to_number(&js_string(v)).unwrap_or(f64::NAN)
        }
        Value::Object(_) => f64::NAN,
    }
}

/// JavaScript's `a + b`: concatenation when either primitive is a string.
fn js_add(a: &Value, b: &Value) -> Value {
    let stringy = |v: &Value| matches!(v, Value::String(_) | Value::Array(_) | Value::Object(_));
    if stringy(a) || stringy(b) {
        Value::String(js_string(a) + &js_string(b))
    } else {
        js::number(to_number(a) + to_number(b))
    }
}

/// undici's error for a failed `fetch`.
#[allow(clippy::needless_pass_by_value)] // used as `map_err(fetch_error)`
pub(crate) fn fetch_error(e: reqwest::Error) -> ToolError {
    ToolError::Failed(if e.is_timeout() {
        "The operation was aborted due to timeout".into()
    } else {
        "fetch failed".into()
    })
}

/// `if (!response.ok)`: the Graph error with its JSON body (`{}` when not JSON).
async fn ok_or_graph_error(resp: reqwest::Response) -> Result<reqwest::Response, ToolError> {
    ok_or_api_error(resp, "Microsoft Graph").await
}

/// `throw new Error(`${api} error (${status}): ${JSON.stringify(body or {})}`)`.
pub(crate) async fn ok_or_api_error(
    resp: reqwest::Response,
    api: &str,
) -> Result<reqwest::Response, ToolError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let bytes = resp.bytes().await.unwrap_or_default();
    let error = serde_json::from_str::<Value>(&utf8_decode(&bytes))
        .map_or_else(|_| json!({}), js::normalize);
    Err(ToolError::Failed(format!(
        "{api} error ({}): {}",
        status.as_u16(),
        js::stringify(&error)
    )))
}

/// `response.json()`.
pub(crate) async fn json_body(resp: reqwest::Response) -> Result<Value, ToolError> {
    let bytes = resp.bytes().await.map_err(fetch_error)?;
    let text = utf8_decode(&bytes);
    if js::trim(&text).is_empty() {
        return Err(ToolError::Failed("Unexpected end of JSON input".into()));
    }
    // ponytail: serde's parse error text, not V8's `SyntaxError` message; port V8's text if a caller matches on it.
    serde_json::from_str::<Value>(&text)
        .map(js::normalize)
        .map_err(|e| ToolError::Failed(format!("Unexpected token in JSON: {e}")))
}

/// WHATWG UTF-8 decode as `Response.text()`: BOM dropped, bad bytes replaced.
pub(crate) fn utf8_decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_coercions() {
        assert_eq!(js_add(&json!(0), &json!(20)), json!(20));
        assert_eq!(js_add(&json!("5"), &json!(20)), json!("520"));
        assert_eq!(js_add(&json!(true), &json!(2)), json!(3));
        assert!(ge(3, &json!("3")));
        assert!(!ge(3, &json!("x")));
        assert!(to_number(&json!([4])) > 3.0);
        assert_eq!(js_length(&json!("é😀")), Some(3));
        assert_eq!(
            untrusted_source("email_read").as_deref(),
            Some("microsoft365:email_read")
        );
        assert_eq!(untrusted_source("email_send"), None);
        assert_eq!(handlers().len(), 29);
    }

    #[test]
    fn batch_details_follow_node_fallbacks() {
        let d = json!({ "id": "m", "from": { "emailAddress": { "address": "a@x" } }, "toRecipients": [{ "emailAddress": {} }, { "emailAddress": { "address": "b@y" } }], "isRead": false });
        assert_eq!(
            summarize_detail(&d),
            Some(
                json!({ "id": "m", "from": "a@x", "fromName": "", "to": ["b@y"], "subject": "", "date": "", "snippet": "", "isRead": false, "categories": [] })
            )
        );
        assert_eq!(summarize_detail(&json!({ "toRecipients": "x" })), None);
        assert_eq!(summarize_detail(&json!({ "toRecipients": [null] })), None);
        assert_eq!(summarize_detail(&Value::Null), None);
    }
}
