//! The `notes` tool group (`src/tools/notes/index.ts`) in the personal
//! scope, over the note service the `/api/notes` routes already port
//! ([`crate::routes::notes_write`]): `write_note`, `read_note`, `list_notes`,
//! `capture_note`, `archive_note`, `query_notes`, and `search_notes` /
//! `suggest_links` over the install's embedding client
//! ([`crate::note_embed`]; refused as Node's `requires: ['embedding']`
//! while no embedding model is configured). It lives in this crate
//! because that service does; it implements `octipus_tools::ToolGroup` like
//! every other group.
//!
//! A write whose body carries to-do markers saves like the route's: the
//! markers normalized and the to-dos of the lines it ticks reconciled.
//!
//! `write_meeting_note` is Node's `ingestMeeting` (src/core/knowledge/meetings.ts);
//! `export_canvas` reads the canvas route's projection ([`crate::routes::graph::canvas`]),
//! so it needs the front's state ([`Notes::with_state`]); `sync_vault`
//! answers Node's disabled refusal (see [`Notes::sync_vault`]).
//!
//! Deliberate fix (known issue #10): a database error answers
//! `Note query failed.` and an id Postgres cannot read as a uuid answers as
//! an unknown note, where Node throws Drizzle's `Failed query: …`.

use octipus_models::content::Content;
use octipus_models::js;
use octipus_rag::{link_rule, slugify};
use octipus_tools::middleware::CREDENTIAL_REFUSAL;
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};
use serde_json::{Map, Value, json};
// The dynamic SQL interpolates only constants of the notes routes.
use sqlx::{AssertSqlSafe, PgPool};

use std::sync::Arc;

use crate::AppState;
use crate::pipeline::Failure;
use crate::routes::knowledge::embedding_on;
use crate::routes::notes::{PERSONAL, ROW_JSON, rows};
use crate::routes::notes_write::{
    Captured, Refused, SaveInput, Scope, archive, capture_line, linked_tasks, note_by_id,
    resolve_slug, save, text, today,
};

const ID: &str = "notes";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "write",
        description: "Create, edit, capture, and archive notes",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "read",
        description: "Read, list, and search notes",
        default_level: Level::Allow,
        dangerous: false,
    },
];

const QUERY_FAILED: &str = "Note query failed.";

/// The `notes` group on a database pool. Handlers run on the blocking pool
/// (see `octipus_tools::middleware::run_handler`) and block on the runtime.
pub struct Notes {
    db: PgPool,
    handlers: Vec<Handler>,
    /// The front the graph reads (`export_canvas`) and space turns go through.
    state: Option<Arc<AppState>>,
}

impl Notes {
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self {
            db,
            handlers: handlers(),
            state: None,
        }
    }

    /// The group reading the front's graph and space notes.
    #[must_use]
    pub fn with_state(mut self, state: Arc<AppState>) -> Self {
        self.state = Some(state);
        self
    }
}

type Param = (
    &'static str,
    &'static str,
    &'static str,
    bool,
    Option<Value>,
);

#[allow(clippy::too_many_lines)] // one declaration per handler, Node's texts
fn handlers() -> Vec<Handler> {
    let h = |name, description, permission_action, params: &[Param]| Handler {
        name,
        description,
        parameters: parameter_schema(params),
        permission_action,
    };
    let mut write_note = h(
        "write_note",
        "Create or update a markdown note. Use [[Wikilinks]] to connect to other notes/entities and #tags to categorise — both are wired into the knowledge graph automatically. Pass id to edit an existing note; omit it to create (slug derives from slug or title). In a shared space that takes the agent's changes as suggestions (the default), a change to an existing note becomes your pending edit proposal for a member to accept; a new note is created.",
        "write",
        &[
            ("title", "string", "Note title", true, None),
            (
                "body",
                "string",
                "Markdown body (may contain [[wikilinks]] and #tags)",
                false,
                None,
            ),
            (
                "id",
                "string",
                "Existing note id to update (omit to create)",
                false,
                None,
            ),
            (
                "slug",
                "string",
                "Explicit slug (defaults to a slug of the title)",
                false,
                None,
            ),
            (
                "note_kind",
                "string",
                "note (default) | moc | literature | …",
                false,
                None,
            ),
            (
                "tags",
                "array",
                "Explicit tags (unioned with #tags from the body)",
                false,
                None,
            ),
            (
                "base_sha256",
                "string",
                "Required to change the body of an existing shared-space note: the sha256 read_note returned (read_note first). Your change is merged with what others wrote since; a clash is refused — read the note again and reapply.",
                false,
                None,
            ),
        ],
    );
    write_note.parameters["properties"]["tags"]["items"] = json!({ "type": "string" });
    let mut meeting = h(
        "write_meeting_note",
        "Save what happened in a meeting, so it can be searched later and connected to the people who were there. Pass the attendees and each becomes an edge to their profile — bound when a profile exists, and left as a ghost that binds automatically if the profile is created later. Re-saving the same title on the same date updates the same note, so this is safe to call again with fuller notes. Use this rather than write_note whenever the content is a meeting: it is what makes \"what did we agree with Ada in March\" answerable.",
        // No `permissionAction`: Node checks the tool's own name.
        "write_meeting_note",
        &[
            (
                "title",
                "string",
                "What the meeting was — used with the date to identify the note",
                true,
                None,
            ),
            (
                "body",
                "string",
                "The notes: decisions, actions and who owns them",
                false,
                None,
            ),
            (
                "at",
                "string",
                "When it happened, ISO-8601. Defaults to now.",
                false,
                None,
            ),
            (
                "attendees",
                "array",
                "Who was there — names, email addresses, or \"Name <email>\"",
                false,
                None,
            ),
            (
                "source",
                "string",
                "Where this came from, e.g. pasted, transcript, google",
                false,
                None,
            ),
        ],
    );
    meeting.parameters["properties"]["attendees"]["items"] = json!({ "type": "string" });
    vec![
        write_note,
        h(
            "read_note",
            "Read a note by id or slug, including its backlinks (what links to it) and its linked to-dos (`linkedTasks`: made from its lines — `line` is the marker ` ^todo-…` at the end of that line — or attached). To make to-dos from a note's task lines use the tasks tool's todos_from_note.",
            "read",
            &[
                ("id", "string", "Note id", false, None),
                (
                    "slug",
                    "string",
                    "Note slug (alternative to id)",
                    false,
                    None,
                ),
            ],
        ),
        h(
            "list_notes",
            "List notes (newest first), optionally filtered by kind or tag.",
            "read",
            &[
                (
                    "kind",
                    "string",
                    "Filter by note_kind (e.g. daily, moc)",
                    false,
                    None,
                ),
                ("tag", "string", "Filter by tag", false, None),
                (
                    "limit",
                    "number",
                    "Max results (default 50)",
                    false,
                    Some(json!(50)),
                ),
            ],
        ),
        h(
            "search_notes",
            "Hybrid (semantic + keyword) search over note content. Returns matching notes; use read_note for the full body.",
            "read",
            &[
                ("query", "string", "Search query", true, None),
                (
                    "limit",
                    "number",
                    "Max results (default 5)",
                    false,
                    Some(json!(5)),
                ),
            ],
        ),
        h(
            "capture_note",
            "Quick capture — append a timestamped line to today's daily note (created on first use). [[wikilinks]] and #tags in the text are wired immediately.",
            "write",
            &[
                ("text", "string", "Text to capture", true, None),
                (
                    "date",
                    "string",
                    "Target day (YYYY-MM-DD); defaults to today",
                    false,
                    None,
                ),
            ],
        ),
        meeting,
        h(
            "import_calendar_meetings",
            "Create a meeting note for each event on the user's connected calendars (Google and/or Microsoft) in a window around today, with the attendees linked. Skips all-day entries, and never overwrites a note somebody has already written into — so it is safe to run every morning. Reports which calendars answered; if none are connected it says so rather than returning an empty list as if the diary were empty.",
            "import_calendar_meetings",
            &[
                (
                    "days_back",
                    "number",
                    "How many days before today to import (default 1)",
                    false,
                    Some(json!(1)),
                ),
                (
                    "days_ahead",
                    "number",
                    "How many days after today to import (default 1)",
                    false,
                    Some(json!(1)),
                ),
                (
                    "include_all_day",
                    "boolean",
                    "Include all-day entries (holidays, out-of-office). Default false.",
                    false,
                    Some(json!(false)),
                ),
            ],
        ),
        h(
            "suggest_links",
            "Suggest related but not-yet-linked entities for a note, using semantic similarity. Returns candidates — use link_knowledge (knowledge tool) to accept one.",
            "read",
            &[
                ("note_id", "string", "Note id", true, None),
                (
                    "limit",
                    "number",
                    "Max suggestions (default 5)",
                    false,
                    Some(json!(5)),
                ),
            ],
        ),
        h(
            "archive_note",
            "Archive (soft-delete) a note. It is hidden from default listings but not destroyed. In a shared space that takes the agent's changes as suggestions, it is proposed instead.",
            "write",
            &[("id", "string", "Note id", true, None)],
        ),
        h(
            "query_notes",
            "Bases-style query — list notes filtered by kind, tag, and frontmatter property equality, with a chosen sort. Returns a table of matching notes.",
            "read",
            &[
                ("kind", "string", "Filter by note_kind", false, None),
                ("tag", "string", "Filter by tag", false, None),
                (
                    "frontmatter",
                    "object",
                    "Frontmatter property equality filter, e.g. {\"status\":\"active\"}",
                    false,
                    None,
                ),
                (
                    "sort",
                    "string",
                    "updated (default) | created | title | date",
                    false,
                    None,
                ),
                ("order", "string", "asc | desc (default)", false, None),
                (
                    "limit",
                    "number",
                    "Max rows (default 100)",
                    false,
                    Some(json!(100)),
                ),
            ],
        ),
        h(
            "export_canvas",
            "Build a JSON Canvas (jsoncanvas.org) of the neighbourhood around a note — the note at the centre, linked entities on a ring. Opens natively in Obsidian; persist it by writing it to the vault as a .canvas file.",
            "read",
            &[
                (
                    "entry_type",
                    "string",
                    "Entry entity type (e.g. note)",
                    true,
                    None,
                ),
                ("entry_id", "string", "Entry entity id", true, None),
                (
                    "hops",
                    "number",
                    "Neighbourhood radius (default 1)",
                    false,
                    Some(json!(1)),
                ),
            ],
        ),
        h(
            "sync_vault",
            "Sync notes to/from a real Obsidian vault directory. Requires vaultSync enabled in config. DB is authoritative — on import, files that differ from existing notes are reported as conflicts and skipped unless force=true.",
            "write",
            &[
                (
                    "direction",
                    "string",
                    "export (DB→vault) | import (vault→DB)",
                    true,
                    None,
                ),
                (
                    "force",
                    "boolean",
                    "On import, let the file win over a differing DB note",
                    false,
                    Some(json!(false)),
                ),
            ],
        ),
    ]
}

// ── helpers ──────────────────────────────────────────────────────────────

/// `reposFor` → `agentPrincipal`: a tool on user data needs the user.
fn user(ctx: &ToolContext) -> Result<&str, ToolError> {
    if ctx.user_id.is_empty() {
        return Err(ToolError::Failed(
            "Agent context has no userId: a tool reading user data needs the user it works for"
                .into(),
        ));
    }
    Ok(&ctx.user_id)
}

fn not_ported(what: &str, waits_for: &str) -> ToolError {
    ToolError::NotExecuted(format!(
        "notes: {what} is not served by the Rust backend yet (needs {waits_for}); nothing was changed."
    ))
}

/// A database failure (known issue #10: no SQL in the answer).
fn failed(e: &Failure) -> ToolError {
    tracing::warn!(error = %e, "notes tool: query failed");
    ToolError::Failed(QUERY_FAILED.into())
}

/// Postgres refused the id as a uuid (`22P02`): Node's Drizzle query throws
/// there; the note simply does not exist.
fn bad_uuid(e: &Failure) -> bool {
    e.to_string().contains("invalid input syntax for type uuid")
}

/// JavaScript's `String(v)` for the argument types a model sends.
// ponytail: objects/arrays stringify as JSON, not "[object Object]"; add when a caller sends them.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => js::stringify(other),
    }
}

/// `(args.x as string) || undefined`.
fn truthy_text(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).filter(|v| js::truthy(v)).map(js_string)
}

/// `Number(v)` of a JSON argument (`None` is `NaN`).
fn js_number(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => js::string_to_number(s),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// `(args.x as number) || fallback` as a SQL limit: a value Postgres would
/// refuse as `bigint` (a fraction, `NaN`) is a query failure, as in Node.
fn limit(
    args: &Map<String, Value>,
    key: &str,
    fallback: f64,
    clamp: Option<(f64, f64)>,
) -> Result<i64, ToolError> {
    let n = args
        .get(key)
        .filter(|v| js::truthy(v))
        .map_or(Some(fallback), js_number);
    let n = match (n, clamp) {
        (Some(n), Some((lo, hi))) => Some(n.clamp(lo, hi)),
        (n, _) => n,
    };
    match n {
        // Whole and within i64 by the checks.
        #[allow(clippy::cast_possible_truncation)]
        Some(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Ok(n as i64),
        _ => Err(ToolError::Failed(QUERY_FAILED.into())),
    }
}

/// `createdByAgentId`: a spawned agent's write is stamped, the root's is the user's.
fn agent_of(ctx: &ToolContext) -> Option<&str> {
    (!ctx.role.is_empty() && !ctx.root).then_some(ctx.agent_id.as_str())
}

/// `normalizeDay`: the route's reading ([`notes_write::normalize_day`]),
/// its refusal thrown.
fn normalize_day(day: &str) -> Result<String, ToolError> {
    crate::routes::notes_write::normalize_day(Some(day))
        .ok_or_else(|| ToolError::Failed(format!("Invalid date for daily note: {day}")))
}

/// `ToolPolicyRefusalError` from `assertNoCredentialTemplates` in `save`.
fn credentials_refused() -> ToolError {
    ToolError::NotExecuted(CREDENTIAL_REFUSAL.into())
}

// ── meetings (src/core/knowledge/meetings.ts) ────────────────────────────

/// One attendee as `parseAttendees` reads it: `(name, email)`.
type Attendee = (Option<String>, Option<String>);

/// `MeetingInput` of one `ingestMeeting` write.
struct Meeting<'a> {
    title: &'a str,
    at: String,
    attendees: Vec<Attendee>,
    source: &'a str,
    body: Option<&'a str>,
    external_id: Option<&'a str>,
    /// `baseSha256`: the body the importer read; a change since refuses.
    if_sha: Option<&'a str>,
}

/// The placeholder an imported meeting body ends with (`hasOwnNotes`).
const MEETING_PLACEHOLDER: &str = "_Add what was decided and who owns what._";

/// `eventBody`: the invite text an event carries.
fn event_body(e: &Value) -> String {
    let text = |k: &str| e[k].as_str().filter(|v| !v.is_empty());
    let mut lines: Vec<String> = Vec::new();
    if let Some(l) = text("location") {
        lines.push(format!("**Where:** {l}"));
    }
    if let Some(end) = text("end") {
        lines.push(format!("**Until:** {end}"));
    }
    if e["organizer"].is_object() {
        let o = &e["organizer"];
        let who = o["name"]
            .as_str()
            .or(o["email"].as_str())
            .unwrap_or("unknown");
        lines.push(format!("**Organiser:** {who}"));
    }
    if let Some(d) = text("description") {
        lines.extend(["", "## From the invite", "", d].map(str::to_owned));
    }
    lines.extend(["", "## Notes", "", MEETING_PLACEHOLDER].map(str::to_owned));
    lines.join("\n")
}

/// `clampDays`.
fn clamp_days(raw: Option<&Value>, fallback: f64) -> f64 {
    let n = match raw {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js::trim(s).parse().unwrap_or(f64::NAN),
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    };
    if n.is_finite() {
        n.floor().clamp(0.0, 60.0)
    } else {
        fallback
    }
}

/// `parseAttendees`: a bare name, an address, or `Name <email>`.
fn parse_attendees(raw: Option<&Value>) -> Vec<Attendee> {
    let Some(Value::Array(items)) = raw else {
        return vec![];
    };
    let mut out = Vec::new();
    for entry in items {
        let text = js::trim(&if entry.is_null() {
            String::new()
        } else {
            js_string(entry)
        })
        .to_owned();
        if text.is_empty() {
            continue;
        }
        if let Some((name, email)) = angled(&text) {
            let name = js::trim(name);
            let name = (!name.is_empty()).then(|| strip_quote(name));
            out.push((name, Some(js::trim(email).to_owned())));
            continue;
        }
        out.push(if text.contains('@') && !text.contains(' ') {
            (None, Some(text))
        } else {
            (Some(text), None)
        });
    }
    out
}

/// `/^(.*?)\s*<([^>]+)>$/`: the earliest `<` after which only non-`>`
/// characters run to the closing `>`.
fn angled(text: &str) -> Option<(&str, &str)> {
    let inner = text.strip_suffix('>')?;
    let floor = inner.rfind('>').map_or(0, |i| i + 1);
    let lt = floor + inner[floor..].find('<')?;
    let email = &inner[lt + 1..];
    (!email.is_empty()).then(|| (inner[..lt].trim_end(), email))
}

/// `.replace(/^["']|["']$/g, '')`.
fn strip_quote(s: &str) -> String {
    let s = s.strip_prefix(['"', '\'']).unwrap_or(s);
    s.strip_suffix(['"', '\'']).unwrap_or(s).to_owned()
}

/// `attendeeName`.
fn attendee_name((name, email): &Attendee) -> String {
    if let Some(name) = name.as_deref().map(js::trim).filter(|n| !n.is_empty()) {
        return name.to_owned();
    }
    match email.as_deref().map(js::trim).filter(|e| !e.is_empty()) {
        Some(email) => email.split('@').next().unwrap_or_default().to_owned(),
        None => "unknown".to_owned(),
    }
}

/// `meetingSlug`.
fn meeting_slug(title: &str, at: &str) -> String {
    let day = &at[..js::utf16_to_byte(at, 10)];
    let base = slugify(title);
    let base = if base.is_empty() { "meeting" } else { &base };
    let slug = format!("meeting-{day}-{base}");
    slug[..js::utf16_to_byte(&slug, 120)].to_owned()
}

/// `renderMeetingNote`.
fn render_meeting(at: &str, names: &[String], source: Option<&str>, body: Option<&str>) -> String {
    let mut lines = vec![format!("**When:** {at}")];
    if !names.is_empty() {
        let attendees: Vec<String> = names.iter().map(|n| format!("[[{n}]]")).collect();
        lines.push(format!("**Attendees:** {}", attendees.join(", ")));
    }
    if let Some(source) = source.filter(|s| !s.is_empty()) {
        lines.push(format!("**Source:** {source}"));
    }
    lines.push(String::new());
    let body = js::trim(body.unwrap_or_default());
    lines.push(if body.is_empty() {
        "_No notes recorded._".to_owned()
    } else {
        body.to_owned()
    });
    lines.push(String::new());
    lines.join("\n")
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// `new Date(raw).toISOString()`, its `RangeError` thrown.
fn iso_of(raw: &str) -> Result<String, ToolError> {
    let invalid = || ToolError::Failed("Invalid time value".into());
    let ms = crate::routes::spaces::parse_js_date(raw).ok_or_else(invalid)?;
    // A JS time value is a whole number of milliseconds.
    #[allow(clippy::cast_possible_truncation)]
    let at = chrono::DateTime::from_timestamp_millis(ms as i64).ok_or_else(invalid)?;
    Ok(at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// `findAttendeeProfile`: an `email` fact, else the exact name, among the
/// user's profiles newest first; a partial name never binds.
async fn attendee_profile(db: &PgPool, user: &str, (name, email): &Attendee) -> Option<String> {
    let lower = |s: &Option<String>| {
        s.as_deref()
            .map(|s| js::trim(s).to_lowercase())
            .filter(|s| !s.is_empty())
    };
    let (name, email) = (lower(name), lower(email));
    let profiles: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, name, facts::text FROM profiles WHERE user_id = $1::uuid ORDER BY updated_at DESC",
    )
    .bind(user)
    .fetch_all(db)
    .await
    .ok()?;
    let profiles: Vec<(String, String, Option<Value>)> = profiles
        .into_iter()
        .map(|(id, name, facts)| (id, name, facts.and_then(|f| serde_json::from_str(&f).ok())))
        .collect();
    if let Some(email) = &email {
        let has_email = |facts: &Option<Value>| {
            facts
                .as_ref()
                .and_then(Value::as_array)
                .is_some_and(|facts| {
                    facts.iter().any(|f| {
                        f.get("key")
                            .and_then(Value::as_str)
                            .is_some_and(|k| k.to_lowercase() == "email")
                            && js::trim(&js_string(f.get("value").unwrap_or(&Value::Null)))
                                .to_lowercase()
                                == *email
                    })
                })
        };
        if let Some((id, _, _)) = profiles.iter().find(|p| has_email(&p.2)) {
            return Some(id.clone());
        }
    }
    let name = name?;
    profiles
        .into_iter()
        .find(|p| js::trim(&p.1).to_lowercase() == name)
        .map(|p| p.0)
}

/// `isModuleOn(id)` of the install's settings.
async fn module_on(db: &PgPool, id: &str) -> bool {
    match crate::pipeline::settings::Settings::load(db, &octipus_core::config::Env::new()).await {
        Ok(s) => crate::routes::tool_registry::modules_on(&s.modules_enabled).contains(id),
        Err(e) => {
            tracing::warn!(error = %e, "notes tool: settings read failed");
            false
        }
    }
}

// ── handlers ─────────────────────────────────────────────────────────────

impl Notes {
    /// `search_notes`: `hybridSearch(agentKnowledgeScope, query, limit, NOTE_PURPOSES, 0.6, 0.3)`.
    async fn search_notes(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let user = user(ctx)?;
        let query = args.get("query").map(js_string).unwrap_or_default();
        let limit = limit(args, "limit", 5.0, None)?;
        let knowledge = octipus_rag::KnowledgeScope::Personal {
            user_id: user.to_owned(),
            workspace_id: ctx.workspace_id.clone(),
        };
        let hits = crate::note_embed::hybrid(
            &self.db,
            &knowledge,
            &query,
            limit,
            0.3,
            false,
            Content::of_session(&ctx.session_id),
        )
        .await
        .map_err(ToolError::Failed)?;
        let results: Vec<Value> = hits
            .into_iter()
            .map(|r| {
                let summary = r
                    .abstract_text
                    .filter(|a| !a.is_empty())
                    .unwrap_or_else(|| r.content[..js::utf16_to_byte(&r.content, 200)].to_owned());
                let mut out = json!({ "id": r.id, "sourceId": r.source_id });
                if let Some(title) = r.metadata.get("title").filter(|t| !t.is_null()) {
                    out["title"] = title.clone();
                }
                out["abstract"] = summary.into();
                out["similarity"] = crate::note_embed::fixed3(r.similarity).into();
                out
            })
            .collect();
        Ok(json!({
            "results": results,
            "hint": "sourceId is note:<noteId>. Use read_note to load the full note.",
        }))
    }

    /// `suggest_links`: `suggestForNote(notesScope(context), note_id, limit)`.
    async fn suggest_links(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let user = user(ctx)?;
        let id = args.get("note_id").map(js_string).unwrap_or_default();
        let limit = usize::try_from(limit(args, "limit", 5.0, None)?).unwrap_or(0);
        let s = Scope {
            user,
            ws: ctx.workspace_id.as_deref(),
        };
        let missing = || ToolError::Failed(format!("Note {id} not found for this user"));
        let note = match note_by_id(&self.db, s, &id).await {
            Ok(Some(note)) => note,
            Ok(None) => return Err(missing()),
            Err(e) if bad_uuid(&e) => return Err(missing()),
            Err(e) => return Err(failed(&e)),
        };
        let suggestions = crate::note_embed::suggest(
            &self.db,
            s,
            &note,
            limit,
            Content::of_session(&ctx.session_id),
        )
        .await
        .map_err(|e| failed(&e))?;
        let hint = if suggestions.is_empty() {
            "No suggestions (either nothing related, or no embedding model configured)."
        } else {
            "Accept a suggestion with knowledge.link_knowledge."
        };
        Ok(json!({ "suggestions": suggestions, "hint": hint }))
    }

    async fn write_note(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let user = user(ctx)?;
        let id = truthy_text(args, "id");
        let slug = truthy_text(args, "slug");
        let title = args.get("title").map(js_string).unwrap_or_default();
        let body = args.get("body").and_then(Value::as_str);
        let note_kind = truthy_text(args, "note_kind");
        let tags = match args.get("tags") {
            Some(Value::Array(items)) => items.iter().map(js_string).collect(),
            _ => vec![],
        };
        let s = Scope {
            user,
            ws: ctx.workspace_id.as_deref(),
        };
        let saved = save(
            &self.db,
            s,
            SaveInput {
                id: id.as_deref(),
                slug: slug.as_deref(),
                title: &title,
                body,
                note_kind: note_kind.as_deref(),
                tags,
                created_by_agent_id: agent_of(ctx),
                carries: Content::of_session(&ctx.session_id),
                ..SaveInput::default()
            },
        )
        .await;
        let not_found = || {
            ToolError::Failed(format!(
                "Note {} not found for this user",
                id.as_deref().unwrap_or_default()
            ))
        };
        match saved {
            Ok(Ok(saved)) => {
                let mut out = json!({
                    "id": text(&saved.note, "id"),
                    "slug": text(&saved.note, "slug"),
                    "created": saved.created,
                    "indexed": saved.indexed,
                    "links": { "added": saved.links.0, "removed": saved.links.1 },
                });
                if let Some(why) = saved.not_indexed {
                    out["notIndexed"] = why.into();
                }
                Ok(out)
            }
            Ok(Err(Refused::NotFound)) => Err(not_found()),
            Ok(Err(Refused::Credentials)) => Err(credentials_refused()),
            Ok(Err(Refused::Duplicate)) => Err(ToolError::Failed(
                "A note with this slug already exists".into(),
            )),
            // Neither `createOnly`, `ifSha256` nor `refuse_markers` is asked for here.
            Ok(Err(Refused::Exists { .. } | Refused::Stale(_) | Refused::Markers)) => {
                Err(ToolError::Failed(QUERY_FAILED.into()))
            }
            Err(e) if bad_uuid(&e) => Err(not_found()),
            Err(e) => Err(failed(&e)),
        }
    }

    async fn read_note(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let (id, slug) = (truthy_text(args, "id"), truthy_text(args, "slug"));
        if id.is_none() && slug.is_none() {
            return Err(ToolError::Failed("read_note requires id or slug".into()));
        }
        let user = user(ctx)?;
        let narrow = Scope {
            user,
            ws: ctx.workspace_id.as_deref(),
        };
        let found = match (&id, &slug) {
            (Some(id), _) => note_by_id(&self.db, narrow, id).await,
            // A slug the note was moved away from still finds it.
            (None, Some(slug)) => resolve_slug(&self.db, narrow, &slugify(slug)).await,
            (None, None) => Ok(None),
        };
        let note = match found {
            Ok(Some(note)) => note,
            Ok(None) => return Ok(json!({ "error": "Note not found." })),
            Err(e) if bad_uuid(&e) => return Ok(json!({ "error": "Note not found." })),
            Err(e) => return Err(failed(&e)),
        };
        let nid = text(&note, "id");
        // `getBacklinks(userId, …)`: the edges in reach, the one changed last at the end.
        let backlinks: Vec<(String, String, String, Option<String>)> =
            sqlx::query_as(AssertSqlSafe(format!(
                "SELECT k.from_type, k.from_id::text, k.link_type, k.label FROM knowledge_links k
             WHERE {} AND k.to_type = 'note' AND k.to_id = $3::uuid
             ORDER BY k.updated_at, k.created_at, k.id",
                link_rule("k", "$1", "$2")
            )))
            .bind(user)
            .bind(narrow.ws)
            .bind(nid)
            .fetch_all(&self.db)
            .await
            .map_err(|e| failed(&e.into()))?;
        let backlinks: Vec<Value> = backlinks
            .into_iter()
            .map(|(from_type, from_id, link_type, label)| {
                json!({ "from": { "type": from_type, "id": from_id }, "linkType": link_type, "label": label })
            })
            .collect();
        let tasks = linked_tasks(&self.db, false, narrow, nid)
            .await
            .map_err(|e| failed(&e))?;
        let linked: Vec<Value> = tasks
            .iter()
            .map(|t| {
                let mut out = json!({ "id": t["id"], "title": t["title"], "status": t["status"], "dueAt": t["dueAt"] });
                if let Some(anchor) = t["anchor"].as_str().filter(|a| !a.is_empty()) {
                    out["line"] = format!("^todo-{anchor}").into();
                }
                out
            })
            .collect();
        Ok(json!({
            "id": note["id"],
            "slug": note["slug"],
            "title": note["title"],
            "body": note["body"],
            "tags": note["tags"],
            "noteKind": note["noteKind"],
            "sha256": note["bodySha256"],
            "backlinks": backlinks,
            "linkedTasks": linked,
        }))
    }

    async fn list_notes(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let user = user(ctx)?;
        let limit = limit(args, "limit", 50.0, None)?;
        let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM notes n
             WHERE {PERSONAL} AND ($3::text IS NULL OR n.note_kind = $3) AND ($4::text IS NULL OR $4 = ANY(n.tags))
               AND n.archived_at IS NULL
             ORDER BY n.pinned DESC, (n.note_kind = 'lesson' OR 'session-learning' = ANY(n.tags)) ASC,
               n.updated_at DESC, n.id DESC
             LIMIT $5 OFFSET 0"
        )))
        .bind(user)
        .bind(&ctx.workspace_id)
        .bind(truthy_text(args, "kind"))
        .bind(truthy_text(args, "tag"))
        .bind(limit)
        .fetch_all(&self.db)
        .await
        .map_err(|e| failed(&e.into()))?;
        let notes = rows(&texts).map_err(|e| failed(&e))?;
        let notes: Vec<Value> = notes
            .iter()
            .map(|n| json!({ "id": n["id"], "slug": n["slug"], "title": n["title"], "kind": n["noteKind"], "tags": n["tags"], "updatedAt": n["updatedAt"] }))
            .collect();
        Ok(json!({ "notes": notes }))
    }

    async fn capture_note(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let user = user(ctx)?;
        let line = args.get("text").map(js_string).unwrap_or_default();
        let day = match truthy_text(args, "date") {
            Some(day) => normalize_day(&day)?,
            None => today(),
        };
        let s = Scope {
            user,
            ws: ctx.workspace_id.as_deref(),
        };
        match capture_line(
            &self.db,
            s,
            &day,
            &line,
            false,
            Content::of_session(&ctx.session_id),
        )
        .await
        .map_err(|e| failed(&e))?
        {
            Captured::Note(note) => Ok(
                json!({ "id": text(&note, "id"), "slug": text(&note, "slug"), "captured": true }),
            ),
            Captured::Archived { slug, .. } => Err(ToolError::Failed(format!(
                "The note at {slug} is archived: restore it, or start a fresh one"
            ))),
            Captured::Refused(Refused::Credentials) => Err(credentials_refused()),
            Captured::Refused(_) => Err(ToolError::Failed(format!(
                "Daily note daily/{day} could not take the capture"
            ))),
        }
    }

    async fn archive_note(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let user = user(ctx)?;
        let id = args.get("id").map(js_string).unwrap_or_default();
        let s = Scope {
            user,
            ws: ctx.workspace_id.as_deref(),
        };
        let archived = match archive(&self.db, s, &id).await {
            Ok(done) => done,
            Err(e) if bad_uuid(&e) => false,
            Err(e) => return Err(failed(&e)),
        };
        Ok(json!({ "archived": archived }))
    }

    async fn query_notes(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let sort = args.get("sort").filter(|v| !v.is_null()).map(js_string);
        let order = args.get("order").filter(|v| !v.is_null()).map(js_string);
        if let Some(sort) = sort
            .as_deref()
            .filter(|s| !s.is_empty() && !["updated", "created", "title", "date"].contains(s))
        {
            return Err(ToolError::Failed(format!(
                "Unknown sort \"{sort}\" — use updated | created | title | date."
            )));
        }
        if let Some(order) = order
            .as_deref()
            .filter(|o| !o.is_empty() && !["asc", "desc"].contains(o))
        {
            return Err(ToolError::Failed(format!(
                "Unknown order \"{order}\" — use asc | desc."
            )));
        }
        let user = user(ctx)?;
        let limit = limit(args, "limit", 100.0, Some((1.0, 1000.0)))?;
        let col = match sort.as_deref() {
            Some("created") => "n.created_at",
            Some("title") => "n.title",
            Some("date") => "n.note_date",
            _ => "n.updated_at",
        };
        let dir = if order.as_deref() == Some("asc") {
            "asc"
        } else {
            "desc"
        };
        // `Object.keys(frontmatter).length > 0`, as JSON.
        let fm = args.get("frontmatter").and_then(|f| match f {
            Value::Object(m) if !m.is_empty() => Some(f.to_string()),
            Value::Array(a) if !a.is_empty() => Some(f.to_string()),
            Value::String(s) if !s.is_empty() => Some(f.to_string()),
            _ => None,
        });
        let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM notes n
             WHERE {PERSONAL} AND ($3::text IS NULL OR n.note_kind = $3) AND ($4::text IS NULL OR $4 = ANY(n.tags))
               AND ($5::text IS NULL OR n.frontmatter @> $5::jsonb) AND n.archived_at IS NULL
             ORDER BY {col} {dir}
             LIMIT $6"
        )))
        .bind(user)
        .bind(&ctx.workspace_id)
        .bind(truthy_text(args, "kind"))
        .bind(truthy_text(args, "tag"))
        .bind(fm)
        .bind(limit)
        .fetch_all(&self.db)
        .await
        .map_err(|e| failed(&e.into()))?;
        let notes = rows(&texts).map_err(|e| failed(&e))?;
        let notes: Vec<Value> = notes
            .iter()
            .map(|n| json!({ "id": n["id"], "slug": n["slug"], "title": n["title"], "kind": n["noteKind"], "tags": n["tags"], "noteDate": n["noteDate"], "frontmatter": n["frontmatter"], "updatedAt": n["updatedAt"] }))
            .collect();
        Ok(json!({ "notes": notes }))
    }

    /// `write_meeting_note`: `ingestMeeting` in the user's personal notes of
    /// the agent's workspace, with an `attended` edge per attendee (bound to
    /// their profile, else a ghost that binds when one is created).
    async fn write_meeting_note(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if ctx.user_id.is_empty() {
            return Err(ToolError::Failed(
                "write_meeting_note requires an authenticated user context".into(),
            ));
        }
        let title = args
            .get("title")
            .map_or_else(|| "undefined".to_owned(), js_string);
        let at = match args.get("at").and_then(Value::as_str) {
            Some(at) if !js::trim(at).is_empty() => iso_of(at)?,
            _ => now_iso(),
        };
        let source = match args.get("source") {
            Some(Value::String(s)) => s.clone(),
            _ => "pasted".to_owned(),
        };
        self.ingest_meeting(
            ctx,
            Meeting {
                title: &title,
                at,
                attendees: parse_attendees(args.get("attendees")),
                source: &source,
                body: args.get("body").and_then(Value::as_str),
                external_id: None,
                if_sha: None,
            },
        )
        .await
    }

    /// `ingestMeeting`: the note at the meeting's slug, an edge per attendee.
    async fn ingest_meeting(&self, ctx: &ToolContext, m: Meeting<'_>) -> Result<Value, ToolError> {
        let Meeting {
            title,
            at,
            attendees,
            source,
            body,
            external_id,
            if_sha,
        } = m;
        let user = ctx.user_id.as_str();
        let title = title.to_owned();
        let source = source.to_owned();
        let names: Vec<String> = attendees.iter().map(attendee_name).collect();
        let slug = meeting_slug(&title, &at);
        let mut tags = vec!["meeting".to_owned()];
        if !source.is_empty() {
            tags.push(format!("source/{}", slugify(&source)));
        }
        let body = render_meeting(&at, &names, Some(&source), body);
        let mut frontmatter = Map::new();
        frontmatter.insert("meetingAt".into(), at.clone().into());
        frontmatter.insert(
            "attendees".into(),
            attendees
                .iter()
                .zip(&names)
                .map(|(a, name)| json!({ "name": name, "email": a.1 }))
                .collect(),
        );
        if !source.is_empty() {
            frontmatter.insert("source".into(), source.clone().into());
        }
        if let Some(id) = external_id.filter(|id| !id.is_empty()) {
            frontmatter.insert("externalId".into(), id.into());
        }
        let ws = ctx.workspace_id.as_deref();
        let saved = save(
            &self.db,
            Scope { user, ws },
            SaveInput {
                slug: Some(&slug),
                title: &title,
                body: Some(&body),
                note_kind: Some("meeting"),
                note_date: Some(&at[..js::utf16_to_byte(&at, 10)]),
                tags,
                frontmatter: Some(frontmatter),
                created_by_agent_id: agent_of(ctx),
                carries: Content::of_session(&ctx.session_id),
                if_sha,
                ..SaveInput::default()
            },
        )
        .await;
        let saved = match saved {
            Ok(Ok(saved)) => saved,
            Ok(Err(Refused::Credentials)) => return Err(credentials_refused()),
            Ok(Err(Refused::Duplicate)) => {
                return Err(ToolError::Failed(
                    "A note with this slug already exists".into(),
                ));
            }
            Ok(Err(_)) => return Err(ToolError::Failed(QUERY_FAILED.into())),
            Err(e) => return Err(failed(&e)),
        };
        let note_id = text(&saved.note, "id").to_owned();
        let recorded = self
            .link_meeting_attendees(user, &note_id, &attendees, &names)
            .await;
        let mut out = json!({
            "noteId": note_id,
            "slug": text(&saved.note, "slug"),
            "created": saved.created,
            "indexed": saved.indexed,
            "attendees": recorded,
        });
        if let Some(why) = saved.not_indexed {
            out["notIndexed"] = why.into();
        }
        if recorded.iter().any(|a| a["profileId"].is_null()) && module_on(&self.db, "people").await
        {
            out["hint"] = "Some attendees have no profile yet. Create one with profiles.create_profile and the meeting links to it automatically.".into();
        }
        Ok(out)
    }

    /// `import_calendar_meetings` (src/core/calendar/import-meetings.ts):
    /// a meeting note per event on the calendars the user shows, never over
    /// a note somebody already wrote into.
    #[allow(clippy::too_many_lines)] // one pass in Node's order
    async fn import_calendar_meetings(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if ctx.user_id.is_empty() {
            return Err(ToolError::Failed(
                "import_calendar_meetings requires an authenticated user context".into(),
            ));
        }
        let Some(state) = self.state.as_ref() else {
            return Err(ToolError::Failed(
                "Calendar access is not available here".into(),
            ));
        };
        let day = 86_400_000.0;
        let now = chrono::Utc::now();
        #[allow(clippy::cast_possible_truncation)] // ponytail: clamped to 0..=60 days
        let at = |days: f64| {
            (now + chrono::Duration::milliseconds((days * day) as i64))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let from = at(-clamp_days(args.get("days_back"), 1.0));
        let to = at(clamp_days(args.get("days_ahead"), 1.0));
        let include_all_day = args.get("include_all_day") == Some(&Value::Bool(true));
        let listed = crate::routes::calendar::shown_events(state, &ctx.user_id, &from, &to)
            .await
            .map_err(|e| failed(&e))?;
        let providers = listed["providers"].clone();
        let partial = listed["partial"] == Value::Bool(true);
        if providers.as_array().is_none_or(Vec::is_empty) && !partial {
            return Ok(json!({
                "imported": [],
                "skipped": [],
                "message": "No calendar is connected for this user. Connect Google or Microsoft in Settings > Integrations first.",
            }));
        }
        let ws = ctx.workspace_id.as_deref();
        let (mut imported, mut skipped) = (Vec::new(), Vec::new());
        for event in listed["events"].as_array().into_iter().flatten() {
            let title = event["title"].as_str().unwrap_or_default();
            let start = event["start"].as_str().unwrap_or_default();
            let skip = |reason: &str| json!({ "title": title, "at": start, "reason": reason });
            if event["allDay"] == Value::Bool(true) && !include_all_day {
                skipped.push(skip("all-day entry"));
                continue;
            }
            let existing = crate::routes::notes::by_slug(
                &self.db,
                &ctx.user_id,
                ws,
                &meeting_slug(title, start),
            )
            .await
            .ok()
            .flatten();
            if existing.as_ref().is_some_and(|n| {
                !n["body"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(MEETING_PLACEHOLDER)
            }) {
                skipped.push(skip("note already has your own notes"));
                continue;
            }
            let attendees = event["attendees"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| {
                    let field = |k: &str| a[k].as_str().map(str::to_owned);
                    (field("name"), field("email"))
                })
                .collect();
            let provider = event["provider"].as_str().unwrap_or_default();
            let meeting = Meeting {
                title,
                at: start.to_owned(),
                attendees,
                source: provider,
                body: Some(&event_body(event)),
                external_id: event["id"].as_str(),
                if_sha: existing.as_ref().and_then(|n| n["bodySha256"].as_str()),
            };
            match self.ingest_meeting(ctx, meeting).await {
                Ok(mut result) => {
                    result.as_object_mut().map(|r| r.remove("hint"));
                    result["title"] = title.into();
                    result["at"] = start.into();
                    result["provider"] = provider.into();
                    imported.push(result);
                }
                // One unwritable event must not abort the rest of the import.
                Err(e) => {
                    let reason = e.to_string();
                    tracing::warn!(err = %reason, user = %ctx.user_id, "calendar: failed to import meeting");
                    skipped.push(skip(&reason));
                }
            }
        }
        Ok(json!({
            "imported": imported,
            "skipped": skipped,
            "providers": providers,
            "partial": partial,
        }))
    }

    async fn link_meeting_attendees(
        &self,
        user: &str,
        note_id: &str,
        attendees: &[Attendee],
        names: &[String],
    ) -> Vec<Value> {
        let mut recorded = Vec::new();
        for (attendee, name) in attendees.iter().zip(names) {
            let to_ref = slugify(name);
            if to_ref.is_empty() {
                continue;
            }
            let profile = attendee_profile(&self.db, user, attendee).await;
            let linked = sqlx::query(
                // The edge belongs to the note's workspace, as its wikilinks do.
                "INSERT INTO knowledge_links (user_id, workspace_id, from_type, from_id, to_type, to_id, to_ref, link_type, label, origin)
                 SELECT n.user_id, n.workspace_id, 'note', n.id, $3, $4::uuid, $5, 'attended', $6, 'agent'
                   FROM notes n WHERE n.id = $2::uuid AND n.user_id = $1::uuid
                 ON CONFLICT (user_id, workspace_id, from_type, from_id, to_ref, link_type) DO UPDATE SET
                   label = EXCLUDED.label, origin = EXCLUDED.origin, confidence = NULL,
                   to_id = COALESCE(EXCLUDED.to_id, knowledge_links.to_id),
                   to_type = COALESCE(EXCLUDED.to_type, knowledge_links.to_type),
                   updated_at = now()",
            )
            .bind(user)
            .bind(note_id)
            .bind(profile.as_ref().map(|_| "profile"))
            .bind(&profile)
            .bind(&to_ref)
            .bind(name)
            .execute(&self.db)
            .await;
            match linked {
                Ok(_) => {
                    recorded.push(json!({ "ref": to_ref, "name": name, "profileId": profile }));
                }
                // One bad attendee must not lose the meeting note that already saved.
                Err(e) => {
                    tracing::warn!(error = %e, note = note_id, attendee = name, "meetings: failed to link attendee");
                }
            }
        }
        recorded
    }

    /// `export_canvas`: `CanvasBuilder.fromNeighbourhood(userId, entry, hops)`,
    /// the projection `GET /api/graph/canvas` answers.
    async fn export_canvas(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if ctx.in_space || ctx.space.is_some() {
            return Err(ToolError::Failed(
                "export_canvas is not available in a shared space: the graph walk is per user."
                    .into(),
            ));
        }
        let user = user(ctx)?;
        let Some(state) = &self.state else {
            return Err(ToolError::Failed(
                "export_canvas needs the front's state, which this notes tool was built without"
                    .into(),
            ));
        };
        // `Math.min(5, Math.max(1, hops || 1))`: the walk runs `depth < hops`,
        // so a fraction walks one ring more.
        // ponytail: a non-numeric hops walks 1 ring (Node: NaN walks none); add when a model sends one.
        let hops = args
            .get("hops")
            .filter(|v| js::truthy(v))
            .and_then(js_number)
            .unwrap_or(1.0)
            .clamp(1.0, 5.0)
            .ceil();
        let query = format!(
            "entryType={}&entryId={}&hops={hops}",
            js::encode_uri_component(&args.get("entry_type").map(js_string).unwrap_or_default()),
            js::encode_uri_component(&args.get("entry_id").map(js_string).unwrap_or_default()),
        );
        let principal = crate::pipeline::Principal {
            user: Some(crate::pipeline::User {
                id: user.to_owned(),
                username: String::new(),
                is_admin: false,
                scopes: Vec::new(),
                credential: crate::pipeline::Credential::ApiToken,
                actor_user_id: None,
            }),
            workspace: ctx
                .workspace_id
                .clone()
                .map(|id| crate::pipeline::Workspace::Personal { id }),
        };
        match crate::routes::graph::canvas(
            axum::extract::State(Arc::clone(state)),
            axum::Extension(principal),
            axum::extract::RawQuery(Some(query)),
        )
        .await
        {
            Ok(reply) => Ok(reply.body().clone()),
            // The walk's own refusal (`maxNodes`) is Node's message.
            Err(Failure::Internal(m)) if m.starts_with("Knowledge graph traversal exceeded") => {
                Err(ToolError::Failed(m))
            }
            Err(e) => Err(failed(&e)),
        }
    }

    /// `sync_vault`: Node reads `getConfig().vaultSync`, which no setting key
    /// feeds (`SETTINGS_REGISTRY` has none, and the runtime config is built
    /// from registry keys only), so it is always the schema default
    /// `{ enabled: false }` and every call is refused.
    // ponytail: refusal only; port VaultSync (src/core/knowledge/vault.ts) when Node gains a vaultSync setting.
    #[allow(clippy::unused_self)]
    fn sync_vault(&self) -> ToolError {
        ToolError::Failed(
            "Vault sync is disabled. Enable vaultSync in config and set a path first.".into(),
        )
    }

    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        // Neither reads a space's notes: Node answers them the same in a space.
        if ctx.in_space && !matches!(name, "export_canvas" | "sync_vault") {
            return Err(not_ported(
                &format!("{name} in a shared space"),
                "the Yjs DocHub and edit proposals (4e, 3j)",
            ));
        }
        match name {
            "write_note" => self.write_note(args, ctx).await,
            "read_note" => self.read_note(args, ctx).await,
            "list_notes" => self.list_notes(args, ctx).await,
            "capture_note" => self.capture_note(args, ctx).await,
            "archive_note" => self.archive_note(args, ctx).await,
            "query_notes" => self.query_notes(args, ctx).await,
            "search_notes" => self.search_notes(args, ctx).await,
            "suggest_links" => self.suggest_links(args, ctx).await,
            "write_meeting_note" => self.write_meeting_note(args, ctx).await,
            "import_calendar_meetings" => self.import_calendar_meetings(args, ctx).await,
            "export_canvas" => self.export_canvas(args, ctx).await,
            "sync_vault" => Err(self.sync_vault()),
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}

impl ToolGroup for Notes {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    /// `requires: ['embedding']` of `search_notes` and `suggest_links`.
    fn capability_off(&self, handler: &Handler) -> Option<String> {
        if !matches!(handler.name, "search_notes" | "suggest_links") {
            return None;
        }
        // The async dispatch calls this on a runtime worker, where a bare
        // `block_on` panics ("Cannot start a runtime from within a runtime").
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let on = tokio::task::block_in_place(|| handle.block_on(embedding_on(&self.db)))
            .unwrap_or(false);
        (!on).then(|| octipus_tools::knowledge::EMBEDDING_OFF.to_owned())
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
    fn limits_follow_js_or_and_clamp() {
        let args = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(limit(&args(json!({})), "limit", 50.0, None), Ok(50));
        assert_eq!(
            limit(&args(json!({ "limit": 0 })), "limit", 50.0, None),
            Ok(50)
        );
        assert_eq!(
            limit(&args(json!({ "limit": "7" })), "limit", 50.0, None),
            Ok(7)
        );
        assert_eq!(
            limit(
                &args(json!({ "limit": 5000 })),
                "limit",
                100.0,
                Some((1.0, 1000.0))
            ),
            Ok(1000)
        );
        assert_eq!(
            limit(
                &args(json!({ "limit": -3 })),
                "limit",
                100.0,
                Some((1.0, 1000.0))
            ),
            Ok(1)
        );
        assert!(limit(&args(json!({ "limit": 2.5 })), "limit", 50.0, None).is_err());
        assert!(limit(&args(json!({ "limit": "abc" })), "limit", 50.0, None).is_err());
    }

    #[test]
    fn days_are_checked_or_refused() {
        assert_eq!(normalize_day("2024-02-29"), Ok("2024-02-29".into()));
        assert_eq!(
            normalize_day("2026-02-31"),
            Err(ToolError::Failed(
                "Invalid date for daily note: 2026-02-31".into()
            ))
        );
        assert_eq!(
            normalize_day("2026-12-01T23:30:00-02:00"),
            Ok("2026-12-02".into())
        );
        assert!(matches!(
            normalize_day("Dec 2, 2026"),
            Err(ToolError::Failed(_))
        ));
    }

    #[test]
    fn capture_days_use_utc_across_leap_and_year_boundaries() {
        for (input, expected) in [
            ("2024-03-01T00:30:00+01:00", "2024-02-29"),
            ("2026-01-01T00:30:00+01:00", "2025-12-31"),
            ("2025-12-31T23:30:00-01:00", "2026-01-01"),
            ("2000-02-29", "2000-02-29"),
        ] {
            assert_eq!(normalize_day(input), Ok(expected.into()), "{input}");
        }
        for input in ["1900-02-29", "2024-00-01", "2024-13-01", "2024-01-00"] {
            assert_eq!(
                normalize_day(input),
                Err(ToolError::Failed(format!(
                    "Invalid date for daily note: {input}"
                ))),
                "{input}"
            );
        }
    }

    #[test]
    fn schemas_match_node() {
        let hs = handlers();
        assert_eq!(hs.len(), 12);
        let write = &hs[0];
        assert_eq!(write.parameters["required"], json!(["title"]));
        assert_eq!(
            write.parameters["properties"]["tags"]["items"],
            json!({ "type": "string" })
        );
        assert_eq!(
            hs.iter().filter(|h| h.permission_action == "write").count(),
            4
        );
    }
}

#[cfg(test)]
#[path = "notes_tool_import_tests.rs"]
mod import_tests;
