//! The `cases` tool group (src/tools/cases/index.ts): cases ("Vorgänge") and
//! contacts through the caller's content scope. Each function runs the
//! `/api/cases` or `/api/contacts` handler as the agent's user, so the scope
//! rules, role checks, link resolution and follow-up task are the routes';
//! what the agent path adds is its provenance (`source = 'agent'` with the
//! session) and `externalKey` de-duplication (`createOnce`).

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::session_level::SessionLevels;
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};

use super::route::{
    Front, block, json_body, label, limit, query, schema, str_arg, string_of, value,
};
use crate::routes::records::NodePath;
use crate::routes::{cases, contacts};

const ID: &str = "cases";
const STATUSES: [&str; 4] = ["open", "waiting", "done", "archived"];
const KINDS: [&str; 2] = ["person", "organization"];

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List and read cases and contacts",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Create and change cases, contacts, links and follow-ups",
        default_level: Level::Ask,
        dangerous: false,
    },
];

pub(crate) struct Cases {
    front: Front,
    levels: Arc<SessionLevels>,
    handlers: Vec<Handler>,
}

impl Cases {
    pub(crate) fn new(front: Front, levels: Arc<SessionLevels>, entity_types: &[&str]) -> Self {
        Self {
            front,
            levels,
            handlers: handlers(entity_types),
        }
    }
}

fn contact_props() -> Value {
    json!({
        "kind": { "type": "string", "description": "person (default) or organization", "enum": KINDS },
        "email": { "type": "string", "description": "Email address" },
        "phone": { "type": "string", "description": "Phone number" },
        "street": { "type": "string", "description": "Street and number" },
        "postalCode": { "type": "string", "description": "Postal code" },
        "city": { "type": "string", "description": "City" },
        "country": { "type": "string", "description": "Country" },
        "organizationId": { "type": "string", "description": "The organisation (a contact of kind organization) this person belongs to" },
        "tags": { "type": "array", "description": "What the contact is to the business, e.g. [\"client\"]", "items": { "type": "string" } },
        "notes": { "type": "string", "description": "Free notes" },
    })
}

fn with(base: Value, extra: Value) -> Value {
    let (Value::Object(mut a), Value::Object(b)) = (base, extra) else {
        return Value::Null;
    };
    a.extend(b);
    Value::Object(a)
}

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers(entity_types: &[&str]) -> Vec<Handler> {
    let h = |name, description, parameters, permission_action| Handler {
        name,
        description,
        parameters,
        permission_action,
    };
    let status_enum: Vec<&str> = STATUSES.to_vec();
    let mut list_status = status_enum.clone();
    list_status.push("all");
    vec![
        h(
            "list_cases",
            "List cases, active ones (open, waiting) first. Default: active cases only; status \"all\" for every case.",
            schema(
                &json!({
                    "status": { "type": "string", "description": "Filter by status; \"all\" for every status", "enum": list_status },
                    "kind": { "type": "string", "description": "Only cases of this kind, e.g. \"invoice\" or \"complaint\"" },
                    "query": { "type": "string", "description": "Text to match in title and summary" },
                    "limit": { "type": "number", "description": "Max cases (default 50)" },
                }),
                &[],
            ),
            "read",
        ),
        h(
            "get_case",
            "Read one case with everything linked to it (contacts, documents, tasks, notes, …).",
            schema(
                &json!({ "id": { "type": "string", "description": "Case id" } }),
                &["id"],
            ),
            "read",
        ),
        h(
            "create_case",
            "File a new case for a matter of business (an incoming invoice, a complaint, an inquiry). Set kind to name what it is. With externalKey (the matter's id in the system it came from), a case that already exists for that key is returned instead of a duplicate.",
            schema(
                &json!({
                    "title": { "type": "string", "description": "Case title" },
                    "kind": { "type": "string", "description": "What kind of matter, e.g. \"invoice\", \"complaint\", \"inquiry\"" },
                    "summary": { "type": "string", "description": "What the case is about" },
                    "status": { "type": "string", "description": "Initial status (default open)", "enum": status_enum },
                    "assigneeUserId": { "type": "string", "description": "User responsible for the case" },
                    "externalKey": { "type": "string", "description": "Id of the matter in its source system, e.g. \"mail:<message-id>\"" },
                }),
                &["title"],
            ),
            "write",
        ),
        h(
            "update_case",
            "Change a case. Status: open (being worked), waiting (on someone outside), done, archived.",
            schema(
                &json!({
                    "id": { "type": "string", "description": "Case id" },
                    "title": { "type": "string", "description": "New title" },
                    "kind": { "type": "string", "description": "New kind; empty string clears it" },
                    "status": { "type": "string", "description": "New status", "enum": status_enum },
                    "summary": { "type": "string", "description": "New summary" },
                    "assigneeUserId": { "type": "string", "description": "User responsible; empty string unassigns" },
                }),
                &["id"],
            ),
            "write",
        ),
        h(
            "link_to_case",
            "Link an entity (the types in entityType) to a case, with an optional role (\"client\", \"sender\", \"invoice\"). Linking the same entity again changes its role.",
            schema(
                &json!({
                    "caseId": { "type": "string", "description": "Case id" },
                    "entityType": { "type": "string", "description": "What to link", "enum": entity_types },
                    "entityId": { "type": "string", "description": "Id of the entity" },
                    "role": { "type": "string", "description": "What it is to the case" },
                }),
                &["caseId", "entityType", "entityId"],
            ),
            "write",
        ),
        h(
            "unlink_from_case",
            "Remove a link from a case (the linked entity itself stays).",
            schema(
                &json!({
                    "caseId": { "type": "string", "description": "Case id" },
                    "linkId": { "type": "string", "description": "Link id, from get_case" },
                }),
                &["caseId", "linkId"],
            ),
            "write",
        ),
        h(
            "add_follow_up",
            "Set a follow-up (\"Wiedervorlage\") on a case: a task linked to the case that reminds its assignee at remindAt. The assignee defaults to the case's.",
            schema(
                &json!({
                    "caseId": { "type": "string", "description": "Case id" },
                    "title": { "type": "string", "description": "What to follow up on" },
                    "remindAt": { "type": "string", "description": "When to remind, ISO 8601; a bare date is the start of that day" },
                    "dueAt": { "type": "string", "description": "Optional due date, ISO 8601; a bare date is the end of that day" },
                    "notes": { "type": "string", "description": "Optional details" },
                    "assigneeUserId": { "type": "string", "description": "User to remind; defaults to the case's assignee" },
                }),
                &["caseId", "title", "remindAt"],
            ),
            "write",
        ),
        h(
            "find_contacts",
            "Find contacts by name, email or phone (query), tag (\"client\", \"relative\") or kind.",
            schema(
                &json!({
                    "query": { "type": "string", "description": "Text to match in name, email and phone" },
                    "tag": { "type": "string", "description": "Only contacts with this tag" },
                    "kind": { "type": "string", "description": "person or organization", "enum": KINDS },
                    "organizationId": { "type": "string", "description": "Only the people of this organisation" },
                    "limit": { "type": "number", "description": "Max contacts (default 50)" },
                }),
                &[],
            ),
            "read",
        ),
        h(
            "get_contact",
            "Read one contact with the cases it is linked to.",
            schema(
                &json!({ "id": { "type": "string", "description": "Contact id" } }),
                &["id"],
            ),
            "read",
        ),
        h(
            "create_contact",
            "Add a person or organisation. Search with find_contacts first so the same person is not added twice. With externalKey (their id in the system they came from), an existing contact for that key is returned instead.",
            schema(
                &with(
                    json!({ "name": { "type": "string", "description": "Full name or organisation name" } }),
                    with(
                        contact_props(),
                        json!({ "externalKey": { "type": "string", "description": "Id of the contact in its source system" } }),
                    ),
                ),
                &["name"],
            ),
            "write",
        ),
        h(
            "update_contact",
            "Change a contact. Fields not given stay as they are; an empty string clears a field. Address fields replace the whole address when any is given.",
            schema(
                &with(
                    json!({
                        "id": { "type": "string", "description": "Contact id" },
                        "name": { "type": "string", "description": "New name" },
                    }),
                    contact_props(),
                ),
                &["id"],
            ),
            "write",
        ),
    ]
}

/// `idOrNull`.
fn id_or_null(v: &Value) -> Value {
    label(Some(v), usize::MAX).map_or(Value::Null, Value::from)
}

/// `normalizeTags`.
fn tags(v: &Value) -> Value {
    let raw: Vec<String> = match v {
        Value::Array(a) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Value::String(s) => s.split(',').map(str::to_owned).collect(),
        _ => vec![],
    };
    let mut out: Vec<String> = Vec::new();
    for t in raw {
        let t: String = octipus_models::js::trim(&t)
            .to_lowercase()
            .chars()
            .take(50)
            .collect();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out.truncate(20);
    json!(out)
}

/// `addressOf`: street, postalCode, city, country as an object, or null.
fn address(args: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for k in ["street", "postalCode", "city", "country"] {
        if let Some(v) = label(args.get(k), 200) {
            out.insert(k.into(), Value::from(v));
        }
    }
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

fn pick(row: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .map(|k| ((*k).to_owned(), row.get(*k).cloned().unwrap_or(Value::Null)))
        .collect()
}

impl Cases {
    /// `summarizeCase`: reading a case raises the session's level.
    fn case(&self, row: &Value, ctx: &ToolContext) -> Value {
        let mut m = pick(
            row,
            &[
                "id",
                "title",
                "kind",
                "status",
                "summary",
                "assigneeUserId",
                "source",
                "externalKey",
            ],
        );
        let level = self
            .levels
            .read_level(&ctx.session_id, row["protectionLevel"].as_i64());
        m.insert("protectionLevel".into(), json!(level));
        m.extend(pick(row, &["closedAt", "updatedAt"]));
        Value::Object(m)
    }

    fn contact(row: &Value) -> Value {
        Value::Object(pick(
            row,
            &[
                "id",
                "kind",
                "name",
                "email",
                "phone",
                "address",
                "organizationId",
                "tags",
                "notes",
            ],
        ))
    }

    /// The row a route returned for `id`, summarized, or its `{ error }`.
    async fn found_case(
        &self,
        p: &crate::pipeline::Principal,
        id: &str,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let row = value(
            cases::get(
                State(Arc::clone(&self.front.state)),
                Extension(p.clone()),
                NodePath(vec![id.to_owned()]),
            )
            .await,
        )?;
        Ok(if row.get("error").is_some() {
            row
        } else {
            self.case(&row, ctx)
        })
    }

    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // one arm per handler
    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let p = self.front.principal(ctx).await?;
        let st = || State(Arc::clone(&self.front.state));
        let me = || Extension(p.clone());
        let text = |k: &str| str_arg(args, k).map(octipus_models::js::trim);
        let id = |k: &str| args.get(k).map_or_else(String::new, string_of);
        match name {
            "list_cases" => {
                let status = text("status").filter(|s| !s.is_empty());
                let mut q: Vec<(&str, String)> =
                    vec![("limit", limit(args.get("limit"), 50).to_string())];
                match status {
                    Some("all") => {}
                    Some(s) if STATUSES.contains(&s) => q.push(("status", s.to_owned())),
                    Some(_) => return Ok(json!({ "cases": [] })),
                    None => q.push(("active", "true".into())),
                }
                if let Some(k) = label(args.get("kind"), 100) {
                    q.push(("kind", k));
                }
                if let Some(t) = str_arg(args, "query") {
                    q.push(("q", t.to_owned()));
                }
                let rows = value(cases::list(st(), me(), RawQuery(query(&q))).await)?;
                Ok(match rows {
                    Value::Array(rows) => {
                        json!({ "cases": rows.iter().map(|c| self.case(c, ctx)).collect::<Vec<_>>() })
                    }
                    err => err,
                })
            }
            "get_case" => {
                let row = value(cases::get(st(), me(), NodePath(vec![id("id")])).await)?;
                if row.get("error").is_some() {
                    return Ok(row);
                }
                let links = row["links"].clone();
                let mut c = self.case(&row, ctx);
                c["links"] = links;
                Ok(json!({ "case": c }))
            }
            "create_case" => {
                let title: String = text("title")
                    .unwrap_or_default()
                    .chars()
                    .take(500)
                    .collect();
                if title.is_empty() {
                    return Ok(json!({ "error": "title is required" }));
                }
                if let Some(s) = args.get("status")
                    && !s.as_str().is_some_and(|s| STATUSES.contains(&s))
                {
                    return Ok(json!({ "error": format!("Invalid status \"{}\"", string_of(s)) }));
                }
                let key = label(args.get("externalKey"), 300);
                if let Some(key) = &key
                    && let Some(found) = self.front.by_key("cases", &p, key).await?
                {
                    let c = self.found_case(&p, &found, ctx).await?;
                    return Ok(if c.get("error").is_some() {
                        c
                    } else {
                        json!({ "created": false, "case": c })
                    });
                }
                let mut b = Map::new();
                b.insert("title".into(), title.into());
                if let Some(k) = label(args.get("kind"), 100) {
                    b.insert("kind".into(), k.into());
                }
                if let Some(s) = str_arg(args, "summary") {
                    b.insert(
                        "summary".into(),
                        s.chars().take(20_000).collect::<String>().into(),
                    );
                }
                if let Some(s) = args.get("status") {
                    b.insert("status".into(), s.clone());
                }
                if let Some(a) = args
                    .get("assigneeUserId")
                    .and_then(|v| label(Some(v), usize::MAX))
                {
                    b.insert("assigneeUserId".into(), a.into());
                }
                let (h, bytes) = json_body(b);
                let row = value(cases::create(st(), me(), h, bytes).await)?;
                if row.get("error").is_some() {
                    return Ok(row);
                }
                let case_id = row["id"].as_str().unwrap_or_default();
                self.front
                    .stamp("cases", case_id, key.as_deref(), Some(&ctx.session_id))
                    .await?;
                let mut row = row;
                row["source"] = "agent".into();
                row["externalKey"] = key.map_or(Value::Null, Value::from);
                Ok(json!({ "created": true, "case": self.case(&row, ctx) }))
            }
            "update_case" => {
                if let Some(s) = args.get("status")
                    && !s.as_str().is_some_and(|s| STATUSES.contains(&s))
                {
                    return Ok(json!({ "error": format!("Invalid status \"{}\"", string_of(s)) }));
                }
                let mut b = Map::new();
                if let Some(t) = text("title") {
                    if t.is_empty() {
                        return Ok(json!({ "error": "title cannot be empty" }));
                    }
                    b.insert(
                        "title".into(),
                        t.chars().take(500).collect::<String>().into(),
                    );
                }
                if let Some(k) = args.get("kind") {
                    b.insert(
                        "kind".into(),
                        label(Some(k), 100).map_or(Value::Null, Value::from),
                    );
                }
                if let Some(s) = args.get("status") {
                    b.insert("status".into(), s.clone());
                }
                if let Some(s) = str_arg(args, "summary") {
                    b.insert(
                        "summary".into(),
                        s.chars().take(20_000).collect::<String>().into(),
                    );
                }
                if let Some(a) = args.get("assigneeUserId") {
                    b.insert("assigneeUserId".into(), id_or_null(a));
                }
                let (h, bytes) = json_body(b);
                let row =
                    value(cases::update(st(), me(), NodePath(vec![id("id")]), h, bytes).await)?;
                Ok(if row.get("error").is_some() {
                    row
                } else {
                    json!({ "updated": true, "case": self.case(&row, ctx) })
                })
            }
            "link_to_case" => {
                let mut b = Map::new();
                b.insert(
                    "entityType".into(),
                    args.get("entityType").cloned().unwrap_or(Value::Null),
                );
                b.insert("entityId".into(), id("entityId").into());
                if let Some(r) = args.get("role").filter(|r| r.is_string()) {
                    b.insert("role".into(), r.clone());
                }
                let (h, bytes) = json_body(b);
                let link =
                    value(cases::link(st(), me(), NodePath(vec![id("caseId")]), h, bytes).await)?;
                Ok(if link.get("error").is_some() {
                    link
                } else {
                    json!({ "linked": true, "link": link })
                })
            }
            "unlink_from_case" => {
                let r = value(
                    cases::unlink(st(), me(), NodePath(vec![id("caseId"), id("linkId")])).await,
                )?;
                Ok(if r.get("error").is_some() {
                    r
                } else {
                    json!({ "removed": true })
                })
            }
            "add_follow_up" => {
                let title: String = text("title")
                    .unwrap_or_default()
                    .chars()
                    .take(500)
                    .collect();
                if title.is_empty() {
                    return Ok(json!({ "error": "title is required" }));
                }
                let Some(remind) = text("remindAt").filter(|r| !r.is_empty()) else {
                    return Ok(json!({ "error": "remindAt is required" }));
                };
                let mut b = Map::new();
                b.insert("title".into(), title.into());
                b.insert("remindAt".into(), remind.into());
                if let Some(d) = text("dueAt").filter(|d| !d.is_empty()) {
                    b.insert("dueAt".into(), d.into());
                }
                if let Some(n) = str_arg(args, "notes") {
                    b.insert(
                        "notes".into(),
                        n.chars().take(10_000).collect::<String>().into(),
                    );
                }
                if let Some(a) = args.get("assigneeUserId") {
                    b.insert("assigneeUserId".into(), id_or_null(a));
                }
                let (h, bytes) = json_body(b);
                let r = value(
                    cases::follow_up(st(), me(), NodePath(vec![id("caseId")]), h, bytes).await,
                )?;
                if r.get("error").is_some() {
                    return Ok(r);
                }
                let t = &r["task"];
                Ok(json!({
                    "created": true,
                    "task": { "id": t["id"], "title": t["title"], "remindAt": t["remindAt"], "dueAt": t["dueAt"] },
                    "link": r["link"],
                }))
            }
            "find_contacts" => {
                let mut q: Vec<(&str, String)> =
                    vec![("limit", limit(args.get("limit"), 50).to_string())];
                if let Some(t) = str_arg(args, "query") {
                    q.push(("q", t.to_owned()));
                }
                if let Some(t) =
                    str_arg(args, "tag").filter(|t| !octipus_models::js::trim(t).is_empty())
                {
                    q.push(("tag", t.to_owned()));
                }
                if let Some(k) = text("kind").filter(|k| KINDS.contains(k)) {
                    q.push(("kind", k.to_owned()));
                }
                if let Some(o) = label(args.get("organizationId"), usize::MAX) {
                    q.push(("organizationId", o));
                }
                let rows = value(contacts::list(st(), me(), RawQuery(query(&q))).await)?;
                Ok(match rows {
                    Value::Array(rows) => {
                        json!({ "contacts": rows.iter().map(Self::contact).collect::<Vec<_>>() })
                    }
                    err => err,
                })
            }
            "get_contact" => {
                let row = value(contacts::get(st(), me(), Path(id("id"))).await)?;
                if row.get("error").is_some() {
                    return Ok(row);
                }
                let mut c = Self::contact(&row);
                let linked: Vec<Value> = row["cases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|l| {
                        let mut s = self.case(l, ctx);
                        s["role"] = l["role"].clone();
                        s
                    })
                    .collect();
                c["cases"] = linked.into();
                Ok(json!({ "contact": c }))
            }
            "create_contact" => {
                let n: String = text("name").unwrap_or_default().chars().take(300).collect();
                if n.is_empty() {
                    return Ok(json!({ "error": "name is required" }));
                }
                if let Some(k) = args.get("kind")
                    && !k.as_str().is_some_and(|k| KINDS.contains(&k))
                {
                    return Ok(json!({ "error": format!("Invalid kind \"{}\"", string_of(k)) }));
                }
                let key = label(args.get("externalKey"), 300);
                if let Some(key) = &key
                    && let Some(found) = self.front.by_key("contacts", &p, key).await?
                {
                    let c = value(contacts::get(st(), me(), Path(found)).await)?;
                    return Ok(if c.get("error").is_some() {
                        c
                    } else {
                        json!({ "created": false, "contact": Self::contact(&c) })
                    });
                }
                let mut b = Map::new();
                b.insert("name".into(), n.into());
                if let Some(k) = args.get("kind") {
                    b.insert("kind".into(), k.clone());
                }
                for (k, max) in [("email", 320), ("phone", 50), ("notes", 20_000)] {
                    if let Some(v) = label(args.get(k), max) {
                        b.insert(k.into(), v.into());
                    }
                }
                if let a @ Value::Object(_) = address(args) {
                    b.insert("address".into(), a);
                }
                if let Some(o) = label(args.get("organizationId"), usize::MAX) {
                    b.insert("organizationId".into(), o.into());
                }
                b.insert(
                    "tags".into(),
                    args.get("tags").map_or_else(|| json!([]), tags),
                );
                let (_, bytes) = json_body(b);
                let row = value(contacts::create(st(), me(), bytes).await)?;
                if row.get("error").is_some() {
                    return Ok(row);
                }
                self.front
                    .stamp(
                        "contacts",
                        row["id"].as_str().unwrap_or_default(),
                        key.as_deref(),
                        None,
                    )
                    .await?;
                let mut row = row;
                row["externalKey"] = key.map_or(Value::Null, Value::from);
                Ok(json!({ "created": true, "contact": Self::contact(&row) }))
            }
            "update_contact" => {
                if let Some(k) = args.get("kind")
                    && !k.as_str().is_some_and(|k| KINDS.contains(&k))
                {
                    return Ok(json!({ "error": format!("Invalid kind \"{}\"", string_of(k)) }));
                }
                let mut b = Map::new();
                if let Some(n) = text("name") {
                    if n.is_empty() {
                        return Ok(json!({ "error": "name cannot be empty" }));
                    }
                    b.insert(
                        "name".into(),
                        n.chars().take(300).collect::<String>().into(),
                    );
                }
                if let Some(k) = args.get("kind") {
                    b.insert("kind".into(), k.clone());
                }
                for (k, max) in [("email", 320), ("phone", 50), ("notes", 20_000)] {
                    if let Some(v) = args.get(k) {
                        b.insert(
                            k.into(),
                            label(Some(v), max).map_or(Value::Null, Value::from),
                        );
                    }
                }
                if ["street", "postalCode", "city", "country"]
                    .iter()
                    .any(|k| args.contains_key(*k))
                {
                    b.insert("address".into(), address(args));
                }
                if let Some(o) = args.get("organizationId") {
                    b.insert("organizationId".into(), id_or_null(o));
                }
                if let Some(t) = args.get("tags") {
                    b.insert("tags".into(), tags(t));
                }
                let (_, bytes) = json_body(b);
                let row = value(contacts::update(st(), me(), Path(id("id")), bytes).await)?;
                Ok(if row.get("error").is_some() {
                    row
                } else {
                    json!({ "updated": true, "contact": Self::contact(&row) })
                })
            }
            _ => Ok(json!({ "error": format!("Tool 'cases__{name}' not found") })),
        }
    }
}

impl ToolGroup for Cases {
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
        block(self.run_async(name, args, ctx))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_normalize_like_node() {
        assert_eq!(
            tags(&json!(" Client, client ,VIP,,")),
            json!(["client", "vip"])
        );
        assert_eq!(tags(&json!(["A", 3, "a"])), json!(["a"]));
        assert_eq!(
            address(&serde_json::from_value(json!({"city": " Bonn ", "x": 1})).unwrap()),
            json!({"city": "Bonn"})
        );
    }

    #[test]
    fn declares_node_names() {
        let names: Vec<_> = handlers(&["contact"]).iter().map(|h| h.name).collect();
        assert_eq!(names.len(), 11);
        assert_eq!(names[0], "list_cases");
    }
}
