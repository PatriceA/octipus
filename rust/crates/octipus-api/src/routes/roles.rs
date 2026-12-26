//! `/api/roles*`, dark (3j-3b-5b): src/api/routes/roles.ts with the role
//! registry it reads (src/core/agent/role-registry.ts, role-rules.ts,
//! `roleDefinitionOfRow`, retired-tools.ts).
//!
//! Mounted only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `roles`. Node keeps
//! the registry in memory (`ROLE_CONFIGS`, filled at boot by
//! `loadRolesFromDb` and kept by every write); this port derives it from
//! the `roles` table on each request: the built-ins (`contract/seeds.json`)
//! overlaid by their row, then every operator row the registry accepts. A
//! row it refuses is "not loaded", listed with its problems.
//!
//! Before the cutover (c9764a53) a write here does not reach Node's
//! `ROLE_CONFIGS` (no notify channel exists): Node's spawner keeps the
//! roles it booted with.
//!
//! ponytail: roles a plugin package contributes are not listed (the plugin
//! runtime is Node's until P3–P8); none ship.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_models::resolve::{TOPICS, canonical_topic};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::body_object;
use super::tool_registry;
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

/// `BUILTIN_ROLES` (src/core/agent/types.ts): `companion` has no folder, so
/// it is never registered, but no runtime role may take its id.
const BUILTIN_IDS: [&str; 17] = [
    "research",
    "coding",
    "review",
    "qa",
    "communication",
    "general",
    "companion",
    "design",
    "devops",
    "security",
    "data",
    "ai",
    "finance",
    "automation",
    "pm",
    "writing",
    "architecture",
];

/// `RESERVED_ROLE_IDS`.
const RESERVED: [&str; 19] = [
    "root",
    "orchestrator",
    "system",
    "admin",
    "administrator",
    "operator",
    "user",
    "assistant",
    "tool",
    "agent",
    "subagent",
    "supervisor",
    "plugin",
    "mcp",
    "octipus",
    "default",
    "none",
    "all",
    "any",
];

/// `MAX_ROLE_PROMPT_CHARS`.
const MAX_PROMPT: usize = 200_000;

const ROLE_REF: &str =
    "a role id: lowercase letters, digits, - or _, starting with a letter (2-32)";

/// A role folder (`loadRoles`), as `contract/seeds.json` records it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Folder {
    role: String,
    tool_ids: Vec<String>,
    #[serde(default)]
    core_tool_ids: Option<Vec<String>>,
    default_topic: String,
}

#[derive(Deserialize)]
struct Seeds {
    roles: Vec<Folder>,
}

/// The role folders, in `loadRoles` order.
static FOLDERS: LazyLock<Vec<Folder>> = LazyLock::new(|| {
    serde_json::from_str::<Seeds>(include_str!("../../../../../contract/seeds.json")).map_or_else(
        |err| {
            tracing::error!(%err, "contract/seeds.json does not parse; no built-in roles");
            vec![]
        },
        |s| s.roles,
    )
});

// ── role-rules.ts ────────────────────────────────────────────────────────

fn is_builtin(id: &str) -> bool {
    BUILTIN_IDS.contains(&id)
}

/// `ROLE_ID_RE`: `^[a-z][a-z0-9_-]{1,31}$`.
fn role_id_ok(id: &str) -> bool {
    let b = id.as_bytes();
    (2..=32).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// `isLaneName`.
pub(crate) fn is_lane_name(name: &str) -> bool {
    let canonical = canonical_topic(name);
    TOPICS.iter().any(|(v, _)| *v == canonical)
}

/// `isRoleLane`: a text lane.
fn is_role_lane(lane: &str) -> bool {
    let canonical = canonical_topic(lane);
    TOPICS
        .iter()
        .any(|(v, kind)| *v == canonical && *kind == "text")
}

/// `roleIdShapeProblem`.
fn id_shape_problem(id: &str) -> Option<String> {
    if !role_id_ok(id) {
        return Some(format!(
            "role id '{id}' must be 2-32 chars: lowercase letters, digits, - or _, starting with a letter"
        ));
    }
    is_builtin(id).then(|| format!("role id '{id}' is a built-in role and cannot be redefined"))
}

/// `newRoleIdProblem`.
fn new_id_problem(id: &str) -> Option<String> {
    if RESERVED.contains(&id) {
        return Some(format!("role id '{id}' is reserved"));
    }
    is_lane_name(id).then(|| format!("role id '{id}' is the name of a model lane"))
}

/// `isRetiredToolId`.
fn is_retired(id: &str) -> bool {
    matches!(id, "atlassian" | "gitlab" | "connector")
        || id.starts_with("connector:")
        || id.starts_with("connector_")
}

/// `withoutRetiredToolIds`.
fn without_retired(ids: &[String]) -> Vec<String> {
    ids.iter().filter(|id| !is_retired(id)).cloned().collect()
}

/// `unknownToolIds`: ids no registered manifest has (`mcp` is bridged).
fn unknown_tool_ids(ids: &[String]) -> Vec<String> {
    let known: HashSet<&str> = tool_registry::all()
        .iter()
        .map(tool_registry::Registered::id)
        .collect();
    if known.is_empty() {
        return vec![];
    }
    ids.iter()
        .filter(|id| *id != "mcp" && !known.contains(id.as_str()))
        .cloned()
        .collect()
}

/// `localeCompare` for role ids (ICU root: `_` < `-` < digits < letters).
// ponytail: the ids are ASCII; an id outside the shape sorts by its bytes
// after these.
fn locale_key(id: &str) -> Vec<u16> {
    id.bytes()
        .map(|c| match c {
            b'_' => 0,
            b'-' => 1,
            b'0'..=b'9' => 10 + u16::from(c - b'0'),
            b'a'..=b'z' | b'A'..=b'Z' => 100 + u16::from(c.to_ascii_lowercase() - b'a'),
            _ => 200 + u16::from(c),
        })
        .collect()
}

// ── the zod schema of a definition (roleDefinitionSchema) ────────────────

/// JavaScript's `trim()`.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// `string.length` (UTF-16 units).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The zod type name of a value (`received …`).
fn zod_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn expected(kind: &str, v: &Value) -> String {
    format!("Invalid input: expected {kind}, received {}", zod_type(v))
}

/// `z.string().trim().min(min, min_msg).max(max)`; pushes issues at `path`.
fn check_str(
    issues: &mut Vec<String>,
    path: &str,
    v: &Value,
    min: Option<(usize, Option<&str>)>,
    max: usize,
) {
    let Some(s) = v.as_str() else {
        issues.push(issue(path, &expected("string", v)));
        return;
    };
    let len = js_len(js_trim(s));
    if let Some((min, msg)) = min
        && len < min
    {
        let m = msg.map_or_else(
            || format!("Too small: expected string to have >={min} characters"),
            str::to_owned,
        );
        issues.push(issue(path, &m));
    }
    if len > max {
        issues.push(issue(
            path,
            &format!("Too big: expected string to have <={max} characters"),
        ));
    }
}

fn issue(path: &str, msg: &str) -> String {
    if path.is_empty() {
        msg.to_owned()
    } else {
        format!("{path}: {msg}")
    }
}

/// `z.array(item).min(min, msg).max(max)`: a list over `max` reports only
/// that; else the items, then `min`.
fn check_array(
    issues: &mut Vec<String>,
    path: &str,
    v: &Value,
    min: Option<(usize, &str)>,
    max: usize,
    item: impl Fn(&mut Vec<String>, &str, &Value),
) {
    let Some(list) = v.as_array() else {
        issues.push(issue(path, &expected("array", v)));
        return;
    };
    if list.len() > max {
        issues.push(issue(
            path,
            &format!("Too big: expected array to have <={max} items"),
        ));
        return;
    }
    for (i, el) in list.iter().enumerate() {
        item(issues, &format!("{path}.{i}"), el);
    }
    if let Some((min, msg)) = min
        && list.len() < min
    {
        issues.push(issue(path, msg));
    }
}

/// `z.number().int().min(min).max(max)`.
fn check_int(issues: &mut Vec<String>, path: &str, v: &Value, min: f64, max: f64) {
    const SAFE: f64 = 9_007_199_254_740_991.0;
    let Some(n) = v.as_f64() else {
        issues.push(issue(path, &expected("number", v)));
        return;
    };
    if n.fract() != 0.0 {
        issues.push(issue(path, "Invalid input: expected int, received number"));
        return;
    }
    if n > SAFE {
        issues.push(issue(
            path,
            "Too big: expected int to be <=9007199254740991",
        ));
    } else if n < -SAFE {
        issues.push(issue(
            path,
            "Too small: expected int to be >=-9007199254740991",
        ));
    }
    if n < min {
        issues.push(issue(
            path,
            &format!("Too small: expected number to be >={min}"),
        ));
    }
    if n > max {
        issues.push(issue(
            path,
            &format!("Too big: expected number to be <={max}"),
        ));
    }
}

fn tool_ref(issues: &mut Vec<String>, path: &str, v: &Value) {
    check_str(issues, path, v, Some((1, None)), 64);
}

fn role_ref(issues: &mut Vec<String>, path: &str, v: &Value) {
    match v.as_str() {
        Some(s) if role_id_ok(s) => {}
        Some(_) => issues.push(issue(path, ROLE_REF)),
        None => issues.push(issue(path, &expected("string", v))),
    }
}

/// `parseRoleDefinition`'s problems (empty when the definition parses).
fn schema_problems(def: &Map<String, Value>) -> Vec<String> {
    const KEYS: [&str; 13] = [
        "id",
        "displayName",
        "description",
        "systemPrompt",
        "toolIds",
        "coreToolIds",
        "lane",
        "spawns",
        "spawnedBy",
        "criticalRules",
        "readOnly",
        "limits",
        "",
    ];
    let mut p = vec![];
    let missing = Value::Null;
    let req = |k: &str| def.get(k).unwrap_or(&missing);
    if !req("id").is_string() {
        p.push(issue("id", &expected("string", req("id"))));
    }
    if let Some(v) = def.get("displayName") {
        check_str(&mut p, "displayName", v, Some((1, None)), 60);
    }
    if let Some(v) = def.get("description") {
        check_str(&mut p, "description", v, Some((1, None)), 2_000);
    }
    check_str(
        &mut p,
        "systemPrompt",
        req("systemPrompt"),
        Some((1, Some("systemPrompt must not be empty"))),
        MAX_PROMPT,
    );
    check_array(
        &mut p,
        "toolIds",
        req("toolIds"),
        Some((1, "toolIds: at least one tool")),
        200,
        tool_ref,
    );
    if let Some(v) = def.get("coreToolIds") {
        check_array(&mut p, "coreToolIds", v, None, 200, tool_ref);
    }
    check_str(&mut p, "lane", req("lane"), Some((1, None)), 64);
    for key in ["spawns", "spawnedBy"] {
        if let Some(v) = def.get(key) {
            check_array(&mut p, key, v, None, 32, role_ref);
        }
    }
    if let Some(v) = def.get("criticalRules") {
        check_array(&mut p, "criticalRules", v, None, 100, |p, path, v| {
            check_str(p, path, v, Some((1, None)), 4_000);
        });
    }
    if let Some(v) = def.get("readOnly")
        && !v.is_boolean()
    {
        p.push(issue("readOnly", &expected("boolean", v)));
    }
    if let Some(v) = def.get("limits") {
        match v.as_object() {
            None => p.push(issue("limits", &expected("object", v))),
            Some(l) => {
                if let Some(n) = l.get("maxTokens") {
                    check_int(&mut p, "limits.maxTokens", n, 1_000.0, 10_000_000.0);
                }
                if let Some(n) = l.get("maxWallClockMs") {
                    check_int(&mut p, "limits.maxWallClockMs", n, 10_000.0, 86_400_000.0);
                }
                for k in l.keys() {
                    if k != "maxTokens" && k != "maxWallClockMs" {
                        p.push(issue("limits", &format!("Unrecognized key: \"{k}\"")));
                    }
                }
            }
        }
    }
    for k in def.keys() {
        if !KEYS.contains(&k.as_str()) {
            p.push(format!("Unrecognized key: \"{k}\""));
        }
    }
    p
}

// ── the stored row and the registry ──────────────────────────────────────

/// A `roles` row.
#[derive(Clone)]
pub(crate) struct Row {
    role: String,
    tool_ids: Value,
    core_tool_ids: Option<Value>,
    critical_rules: Option<Value>,
    read_only: bool,
    description: Option<String>,
    display_name: Option<String>,
    spawns: Option<Value>,
    spawned_by: Option<Value>,
    limits: Option<Value>,
    default_topic: String,
    system_prompt_template: String,
    is_system: bool,
    customized: bool,
}

/// The columns of [`Row`], jsonb as text.
const ROW_COLS: &str = "role, tool_ids::text, core_tool_ids::text, critical_rules::text, read_only,
    description, display_name, spawns::text, spawned_by::text, limits::text, default_topic,
    system_prompt_template, is_system, customized";

type RawRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    bool,
    bool,
);

/// A jsonb column read as text.
fn jsonb(text: Option<String>) -> Option<Value> {
    text.and_then(|t| serde_json::from_str(&t).ok())
        .filter(|v: &Value| !v.is_null())
}

impl From<RawRow> for Row {
    fn from(r: RawRow) -> Self {
        Self {
            role: r.0,
            tool_ids: jsonb(Some(r.1)).unwrap_or_else(|| json!([])),
            core_tool_ids: jsonb(r.2),
            critical_rules: jsonb(r.3),
            read_only: r.4,
            description: r.5,
            display_name: r.6,
            spawns: jsonb(r.7),
            spawned_by: jsonb(r.8),
            limits: jsonb(r.9),
            default_topic: r.10,
            system_prompt_template: r.11,
            is_system: r.12,
            customized: r.13,
        }
    }
}

/// A jsonb bind (`$n::jsonb`).
fn bind_json(v: Option<&Value>) -> Option<String> {
    v.map(Value::to_string)
}

/// A jsonb list as strings (`String(v)` per item); `None` when not a list.
fn list(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array).map(|a| {
        a.iter()
            .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned))
            .collect()
    })
}

/// `limits` when it lowers something (`maxTokens || maxWallClockMs`).
fn some_limits(v: Option<&Value>) -> Option<Value> {
    let l = v.filter(|v| v.is_object())?;
    let truthy = |k: &str| {
        l.get(k).is_some_and(|x| match x {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
            Value::String(s) => !s.is_empty(),
            _ => true,
        })
    };
    (truthy("maxTokens") || truthy("maxWallClockMs")).then(|| l.clone())
}

/// `roleDefinitionOfRow`.
fn definition_of(row: &Row) -> Map<String, Value> {
    let tools = without_retired(&list(Some(&row.tool_ids)).unwrap_or_default());
    let core: Vec<String> = list(row.core_tool_ids.as_ref())
        .unwrap_or_default()
        .into_iter()
        .filter(|id| tools.contains(id))
        .collect();
    let rules = list(row.critical_rules.as_ref()).unwrap_or_default();
    let mut d = Map::new();
    d.insert("id".into(), json!(row.role));
    d.insert("systemPrompt".into(), json!(row.system_prompt_template));
    d.insert("toolIds".into(), json!(tools));
    d.insert("lane".into(), json!(row.default_topic));
    if let Some(n) = row.display_name.as_ref().filter(|n| !n.is_empty()) {
        d.insert("displayName".into(), json!(n));
    }
    if let Some(n) = row.description.as_ref().filter(|n| !n.is_empty()) {
        d.insert("description".into(), json!(n));
    }
    if !core.is_empty() {
        d.insert("coreToolIds".into(), json!(core));
    }
    if !rules.is_empty() {
        d.insert("criticalRules".into(), json!(rules));
    }
    if row.read_only {
        d.insert("readOnly".into(), json!(true));
    }
    if let Some(s) = list(row.spawns.as_ref()) {
        d.insert("spawns".into(), json!(s));
    }
    if let Some(s) = list(row.spawned_by.as_ref()) {
        d.insert("spawnedBy".into(), json!(s));
    }
    if let Some(l) = some_limits(row.limits.as_ref()) {
        d.insert("limits".into(), l);
    }
    d
}

/// `registerRuntimeRole(def, {kind: 'admin'}, {checkRegisteredTools: false})`:
/// the problems, and whether they are a clash (409).
fn register_problems(def: &Map<String, Value>) -> (Vec<String>, bool) {
    let problems = schema_problems(def);
    if !problems.is_empty() {
        return (problems, false);
    }
    let mut problems = vec![];
    let id = def.get("id").and_then(Value::as_str).unwrap_or("");
    let mut conflict = false;
    if let Some(p) = id_shape_problem(id) {
        problems.push(p);
        conflict = is_builtin(id);
    }
    let tools: Vec<String> = list(def.get("toolIds"))
        .unwrap_or_default()
        .iter()
        .map(|t| js_trim(t).to_owned())
        .collect();
    let tools = without_retired(&tools);
    if tools.is_empty() {
        problems.push("toolIds: at least one tool that still exists".into());
    }
    let not_held: Vec<String> = list(def.get("coreToolIds"))
        .unwrap_or_default()
        .into_iter()
        .map(|t| js_trim(&t).to_owned())
        .filter(|t| !tools.contains(t))
        .collect();
    if !not_held.is_empty() {
        problems.push(format!(
            "coreToolIds must be a subset of toolIds: {}",
            not_held.join(", ")
        ));
    }
    let lane = def.get("lane").and_then(Value::as_str).unwrap_or("");
    let lane = js_trim(lane);
    if !is_role_lane(lane) {
        problems.push(format!("lane must resolve to a text lane (got '{lane}')"));
    }
    (problems, conflict)
}

/// One role a spawn can reach (`ROLE_CONFIGS` entry) or a stored row that
/// did not load.
pub(crate) struct Entry {
    pub role: String,
    /// `config.defaultTopic`.
    pub default_topic: String,
    /// `config.toolIds`.
    pub tool_ids: Vec<String>,
    /// `config.coreToolIds`.
    core_tool_ids: Option<Vec<String>>,
    builtin: bool,
    /// The row behind it (always, for an operator role).
    row: Option<Row>,
    /// The checked definition of an operator role (`roleConfigOf` input).
    def: Option<Map<String, Value>>,
    /// `None` when loaded.
    problems: Option<Vec<String>>,
}

impl Entry {
    /// The one line a model reads when choosing the role.
    pub(crate) fn description(&self) -> Option<&str> {
        self.row
            .as_ref()?
            .description
            .as_deref()
            .filter(|d| !d.is_empty())
    }

    pub(crate) const fn loaded(&self) -> bool {
        self.problems.is_none()
    }
}

/// Every stored row, oldest first (`ROLE_CONFIGS` insertion order).
async fn rows(db: &PgPool) -> Result<Vec<Row>, Failure> {
    let rows: Vec<RawRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLS} FROM roles ORDER BY created_at, role"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Row::from).collect())
}

async fn row<'e>(db: impl sqlx::PgExecutor<'e>, role: &str) -> Result<Option<Row>, Failure> {
    let row: Option<RawRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLS} FROM roles WHERE role = $1 LIMIT 1"
    )))
    .bind(role)
    .fetch_optional(db)
    .await?;
    Ok(row.map(Row::from))
}

/// The built-in `role` as the registry holds it: the folder with its row's
/// columns over it (`loadRolesFromDb`).
fn builtin_entry(folder: &Folder, row: Option<&Row>) -> Entry {
    let Some(r) = row else {
        return Entry {
            role: folder.role.clone(),
            default_topic: folder.default_topic.clone(),
            tool_ids: folder.tool_ids.clone(),
            core_tool_ids: folder.core_tool_ids.clone(),
            builtin: true,
            row: None,
            def: None,
            problems: None,
        };
    };
    let tools = without_retired(&list(Some(&r.tool_ids)).unwrap_or_default());
    let core: Vec<String> = list(r.core_tool_ids.as_ref())
        .unwrap_or_default()
        .into_iter()
        .filter(|id| tools.contains(id))
        .collect();
    Entry {
        role: folder.role.clone(),
        default_topic: r.default_topic.clone(),
        // ponytail: a PATCH that cleared a built-in's core set leaves Node's
        // registry with none until restart; this reads the folder's again.
        core_tool_ids: if core.is_empty() {
            folder.core_tool_ids.clone()
        } else {
            Some(core)
        },
        tool_ids: tools,
        builtin: true,
        row: Some(r.clone()),
        def: None,
        problems: None,
    }
}

/// An operator's row through the registry.
fn operator_entry(r: &Row) -> Entry {
    let def = definition_of(r);
    let (problems, _) = register_problems(&def);
    let tools = without_retired(&list(def.get("toolIds")).unwrap_or_default());
    let core: Vec<String> = list(def.get("coreToolIds"))
        .unwrap_or_default()
        .into_iter()
        .filter(|id| tools.contains(id))
        .collect();
    Entry {
        role: r.role.clone(),
        default_topic: def
            .get("lane")
            .and_then(Value::as_str)
            .map_or_else(String::new, |l| js_trim(l).to_owned()),
        tool_ids: tools,
        core_tool_ids: (!core.is_empty()).then_some(core),
        builtin: false,
        row: Some(r.clone()),
        def: problems.is_empty().then_some(def),
        problems: (!problems.is_empty()).then_some(problems),
    }
}

/// `ROLE_CONFIGS` in insertion order (the built-ins, then the operator rows
/// by creation) and the stored operator rows that did not load.
pub(crate) async fn registry(db: &PgPool) -> Result<Vec<Entry>, Failure> {
    let rows = rows(db).await?;
    let mut out: Vec<Entry> = FOLDERS
        .iter()
        .map(|f| builtin_entry(f, rows.iter().find(|r| r.role == f.role)))
        .collect();
    // A system row with no folder is a retired role: neither registered nor listed.
    out.extend(
        rows.iter()
            .filter(|r| !is_builtin(&r.role) && !r.is_system)
            .map(operator_entry),
    );
    Ok(out)
}

/// `isRegisteredRole`: a key of `ROLE_CONFIGS` (a built-in, or an operator
/// role that loaded).
pub(crate) async fn is_registered_role(db: &PgPool, id: &str) -> Result<bool, Failure> {
    Ok(registry(db)
        .await?
        .iter()
        .any(|e| e.role == id && (e.builtin || e.problems.is_none())))
}

/// The tools `general` holds (`ROLE_CONFIGS.general.toolIds`).
pub(crate) async fn general_tool_ids(db: &PgPool) -> Result<Vec<String>, Failure> {
    let r = row(db, "general").await?;
    Ok(FOLDERS
        .iter()
        .find(|f| f.role == "general")
        .map(|f| builtin_entry(f, r.as_ref()).tool_ids)
        .unwrap_or_default())
}

// ── the routes ───────────────────────────────────────────────────────────

fn admin_required() -> Reply {
    Reply::status(
        StatusCode::FORBIDDEN,
        json!({ "error": "Admin access required" }),
    )
}

fn status(code: StatusCode, error: &str) -> Reply {
    Reply::status(code, json!({ "error": error }))
}

/// `refusal`: 409 for a clash, 400 otherwise.
fn refusal((problems, conflict): (Vec<String>, bool)) -> Reply {
    Reply::status(
        if conflict {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_REQUEST
        },
        json!({ "error": problems.join("; "), "problems": problems }),
    )
}

/// `trimmedList`: trimmed, empties dropped, first of each kept.
fn trimmed_list(v: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for s in v.and_then(Value::as_array).into_iter().flatten() {
        let s = s.as_str().map_or_else(|| s.to_string(), str::to_owned);
        let t = js_trim(&s);
        if !t.is_empty() && !out.iter().any(|o| o == t) {
            out.push(t.to_owned());
        }
    }
    out
}

fn json_list(v: Option<&Value>) -> Value {
    json!(without_retired(&list(v).unwrap_or_default()))
}

/// The body schema (TypeBox): a missing required member, or one of the
/// wrong type, is a 422.
fn check_body(b: &Map<String, Value>, required: &[&str]) -> Result<(), Failure> {
    // PATCH has no `role` member: any value passes there.
    let post = required.contains(&"role");
    let bad = || Failure::Validation("body".into());
    for k in required {
        if !b.contains_key(*k) {
            return Err(bad());
        }
    }
    let strings = |v: &Value| v.as_array().is_some_and(|a| a.iter().all(Value::is_string));
    for (k, v) in b {
        let ok = match k.as_str() {
            "role" => !post || v.is_string(),
            "displayName" | "description" | "defaultTopic" | "systemPromptTemplate" => {
                v.is_string()
            }
            "toolIds" | "coreToolIds" | "criticalRules" => strings(v),
            "readOnly" => v.is_boolean(),
            "spawns" | "spawnedBy" => v.is_null() || strings(v),
            "limits" => {
                v.is_null()
                    || v.as_object().is_some_and(|l| {
                        ["maxTokens", "maxWallClockMs"]
                            .iter()
                            .all(|k| l.get(*k).is_none_or(Value::is_number))
                    })
            }
            _ => true,
        };
        if !ok {
            return Err(bad());
        }
    }
    Ok(())
}

/// `GET /api/roles`.
pub(crate) async fn list_roles(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(status(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let db = state.db()?;
    let mut entries = registry(db).await?;
    entries.retain(|e| e.row.is_some());
    entries.sort_by_key(|e| locale_key(&e.role));
    let mut loaded = vec![];
    let mut unloaded = vec![];
    for e in &entries {
        let Some(r) = e.row.as_ref() else { continue };
        let def = e.def.as_ref();
        let field = |k: &str| def.and_then(|d| d.get(k)).cloned().unwrap_or(Value::Null);
        let mut o = Map::new();
        o.insert("role".into(), json!(e.role));
        o.insert(
            "description".into(),
            json!(r.description.clone().unwrap_or_default()),
        );
        o.insert("toolIds".into(), json_list(Some(&r.tool_ids)));
        o.insert("coreToolIds".into(), json_list(r.core_tool_ids.as_ref()));
        o.insert("readOnly".into(), json!(r.read_only));
        o.insert("customized".into(), json!(r.customized));
        if e.loaded() {
            o.insert(
                "displayName".into(),
                def.and_then(|d| d.get("displayName"))
                    .and_then(Value::as_str)
                    .map_or(Value::Null, |n| json!(js_trim(n))),
            );
            o.insert("defaultTopic".into(), json!(e.default_topic));
            o.insert("lane".into(), json!(canonical_topic(&e.default_topic)));
            o.insert("isSystem".into(), json!(e.builtin));
            o.insert(
                "source".into(),
                json!(if e.builtin { "builtin" } else { "admin" }),
            );
            o.insert("plugin".into(), Value::Null);
            o.insert("spawns".into(), field("spawns"));
            o.insert("spawnedBy".into(), field("spawnedBy"));
            o.insert("limits".into(), field("limits"));
            o.insert("loaded".into(), json!(true));
            o.insert("problems".into(), json!([]));
        } else {
            o.insert("displayName".into(), json!(r.display_name));
            o.insert("defaultTopic".into(), json!(r.default_topic));
            o.insert("lane".into(), json!(canonical_topic(&r.default_topic)));
            o.insert("isSystem".into(), json!(false));
            o.insert("source".into(), json!("admin"));
            o.insert("plugin".into(), Value::Null);
            o.insert("spawns".into(), r.spawns.clone().unwrap_or(Value::Null));
            o.insert(
                "spawnedBy".into(),
                r.spawned_by.clone().unwrap_or(Value::Null),
            );
            o.insert("limits".into(), r.limits.clone().unwrap_or(Value::Null));
            o.insert("loaded".into(), json!(false));
            o.insert("problems".into(), json!(e.problems));
        }
        if user.is_admin {
            o.insert(
                "systemPromptTemplate".into(),
                json!(r.system_prompt_template),
            );
            o.insert(
                "criticalRules".into(),
                json!(list(r.critical_rules.as_ref()).unwrap_or_default()),
            );
        }
        if e.loaded() {
            loaded.push(Value::Object(o));
        } else {
            unloaded.push(Value::Object(o));
        }
    }
    // The registered roles sorted, then the unloaded rows; then all sorted
    // again (`sort` is stable).
    loaded.extend(unloaded);
    let key = |v: &Value| locale_key(v.get("role").and_then(Value::as_str).unwrap_or(""));
    loaded.sort_by_key(key);
    Ok(Reply::ok(json!({ "roles": loaded })))
}

/// `POST /api/roles`.
#[allow(clippy::too_many_lines)] // the checks in Node's order
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    check_body(&b, &["role", "toolIds", "systemPromptTemplate"])?;
    let Some(user) = p.user.as_ref().filter(|u| u.is_admin) else {
        return Ok(admin_required());
    };
    let db = state.db()?;
    let new = match prepare(db, &b).await? {
        Ok(new) => new,
        Err(refused) => return Ok(refused),
    };
    let created = insert(db, &new).await?;
    tracing::info!(role = %new.role, by = %user.id, "Role created");
    Ok(Reply::ok(
        json!({ "role": created, "lane": canonical_topic(&new.default_topic) }),
    ))
}

/// The checks of `POST /api/roles` on a body [`check_body`] passed: the row to
/// write, or the reply that refuses it.
#[allow(clippy::too_many_lines)] // the checks in Node's order
async fn check_new(db: &PgPool, b: &Map<String, Value>) -> Result<Result<Row, Reply>, Failure> {
    let name = js_trim(b.get("role").and_then(Value::as_str).unwrap_or("")).to_lowercase();
    let entries = registry(db).await?;
    if let Some(e) = entries.iter().find(|e| e.role == name && e.loaded()) {
        let by = if e.builtin {
            "Octipus (a built-in role)"
        } else {
            "an operator (Topics page)"
        };
        return Ok(Err(status(
            StatusCode::CONFLICT,
            &format!("Role already exists: {name} (registered by {by})"),
        )));
    }
    if row(db, &name).await?.is_some() {
        return Ok(Err(status(
            StatusCode::CONFLICT,
            &format!("A stored role already has the id {name}; edit or delete it"),
        )));
    }
    if role_id_ok(&name)
        && let Some(reserved) = new_id_problem(&name)
    {
        return Ok(Err(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": reserved, "problems": [reserved] }),
        )));
    }
    let tool_ids = trimmed_list(b.get("toolIds"));
    let prompt = js_trim(
        b.get("systemPromptTemplate")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
    .to_owned();
    if prompt.is_empty() || tool_ids.is_empty() {
        return Ok(Err(status(
            StatusCode::BAD_REQUEST,
            "systemPromptTemplate and at least one toolId are required",
        )));
    }
    let unknown = unknown_tool_ids(&tool_ids);
    if !unknown.is_empty() {
        return Ok(Err(status(
            StatusCode::BAD_REQUEST,
            &format!("unknown toolIds: {}", unknown.join(", ")),
        )));
    }
    let text = |k: &str| {
        b.get(k)
            .and_then(Value::as_str)
            .map(js_trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let default_topic = b
        .get("defaultTopic")
        .and_then(Value::as_str)
        .unwrap_or("everyday")
        .to_owned();
    let core: Vec<String> = trimmed_list(b.get("coreToolIds"))
        .into_iter()
        .filter(|id| tool_ids.contains(id))
        .collect();
    let nullable = |k: &str| b.get(k).filter(|v| !v.is_null()).cloned();
    let new = Row {
        role: name.clone(),
        tool_ids: json!(tool_ids),
        core_tool_ids: Some(json!(core)),
        critical_rules: Some(json!(trimmed_list(b.get("criticalRules")))),
        read_only: b.get("readOnly").and_then(Value::as_bool).unwrap_or(false),
        description: text("description"),
        display_name: text("displayName"),
        spawns: nullable("spawns"),
        spawned_by: nullable("spawnedBy"),
        limits: nullable("limits"),
        default_topic: default_topic.clone(),
        system_prompt_template: prompt,
        is_system: false,
        customized: true,
    };
    let refused = register_problems(&definition_of(&new));
    if !refused.0.is_empty() {
        return Ok(Err(refusal(refused)));
    }
    Ok(Ok(new))
}

/// A role to create from a body as `POST /api/roles` takes it.
pub(crate) async fn prepare(
    db: &PgPool,
    b: &Map<String, Value>,
) -> Result<Result<Row, Reply>, Failure> {
    check_body(b, &["role", "toolIds", "systemPromptTemplate"])?;
    check_new(db, b).await
}

/// Writes a [`prepare`]d role; its id.
pub(crate) async fn insert<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    new: &Row,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO roles (role, tool_ids, core_tool_ids, critical_rules, read_only, description,
           display_name, spawns, spawned_by, limits, default_topic, system_prompt_template,
           is_system, customized)
         VALUES ($1, $2::jsonb, $3::jsonb, $4::jsonb, $5, $6, $7, $8::jsonb, $9::jsonb, $10::jsonb,
           $11, $12, false, true)
         RETURNING role",
    )
    .bind(&new.role)
    .bind(new.tool_ids.to_string())
    .bind(bind_json(new.core_tool_ids.as_ref()))
    .bind(bind_json(new.critical_rules.as_ref()))
    .bind(new.read_only)
    .bind(&new.description)
    .bind(&new.display_name)
    .bind(bind_json(new.spawns.as_ref()))
    .bind(bind_json(new.spawned_by.as_ref()))
    .bind(bind_json(new.limits.as_ref()))
    .bind(&new.default_topic)
    .bind(&new.system_prompt_template)
    .fetch_one(exec)
    .await
}

/// `PATCH /api/roles/{role}`.
#[allow(clippy::too_many_lines)] // one branch per field, as in Node
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(role): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    check_body(&b, &[])?;
    let Some(user) = p.user.as_ref().filter(|u| u.is_admin) else {
        return Ok(admin_required());
    };
    let db = state.db()?;
    // Read, merge and write under the row lock: two PATCHes on different
    // fields must not overwrite each other with a stale read.
    let mut tx = db.begin().await?;
    sqlx::query("SELECT 1 FROM roles WHERE role = $1 FOR UPDATE")
        .bind(&role)
        .execute(&mut *tx)
        .await?;
    let Some(r) = row(&mut *tx, &role).await? else {
        let msg = if FOLDERS.iter().any(|f| f.role == role) {
            format!("Role row not found: {role}")
        } else {
            format!("Unknown role: {role}")
        };
        return Ok(status(StatusCode::NOT_FOUND, &msg));
    };
    let builtin = FOLDERS.iter().any(|f| f.role == role);
    // A system row with no folder is a retired role; any other operator row
    // is registered or repairable.
    if !builtin && r.is_system {
        return Ok(status(
            StatusCode::NOT_FOUND,
            &format!("Unknown role: {role}"),
        ));
    }
    let current = if builtin {
        FOLDERS
            .iter()
            .find(|f| f.role == role)
            .map(|f| builtin_entry(f, Some(&r)))
    } else {
        Some(operator_entry(&r))
    };
    let (cur_tools, cur_core) = match current {
        Some(e) if e.loaded() => (e.tool_ids, e.core_tool_ids),
        // A row that did not load: its stored lists.
        _ => (
            list(Some(&r.tool_ids)).unwrap_or_default(),
            list(r.core_tool_ids.as_ref()),
        ),
    };
    if builtin
        && ["spawns", "spawnedBy", "limits", "displayName"]
            .iter()
            .any(|k| b.contains_key(*k))
    {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            &format!(
                "'{role}' is a built-in role: spawns, spawnedBy, limits and displayName apply to runtime roles only"
            ),
        ));
    }
    let mut next = r.clone();
    next.customized = true;
    let mut new_tools: Option<Vec<String>> = None;
    if b.contains_key("toolIds") {
        let tools = without_retired(&trimmed_list(b.get("toolIds")));
        if tools.is_empty() {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                "toolIds must not be empty — a role with no tools cannot run",
            ));
        }
        let unknown = unknown_tool_ids(&tools);
        if !unknown.is_empty() {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!("unknown toolIds: {}", unknown.join(", ")),
            ));
        }
        next.tool_ids = json!(tools);
        new_tools = Some(tools);
    }
    let effective = new_tools.clone().unwrap_or(cur_tools);
    if b.contains_key("coreToolIds") {
        let core: Vec<String> = trimmed_list(b.get("coreToolIds"))
            .into_iter()
            .filter(|id| effective.contains(id))
            .collect();
        next.core_tool_ids = Some(json!(core));
    } else if new_tools.is_some()
        && let Some(core) = cur_core
    {
        let core: Vec<String> = core
            .into_iter()
            .filter(|id| effective.contains(id))
            .collect();
        next.core_tool_ids = Some(json!(core));
    }
    if b.contains_key("criticalRules") {
        next.critical_rules = Some(json!(trimmed_list(b.get("criticalRules"))));
    }
    if let Some(d) = b.get("description").and_then(Value::as_str) {
        let d = js_trim(d);
        next.description = (!d.is_empty()).then(|| d.to_owned());
    }
    if let Some(prompt) = b.get("systemPromptTemplate").and_then(Value::as_str) {
        let prompt = js_trim(prompt);
        if prompt.is_empty() {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                "systemPromptTemplate must not be empty",
            ));
        }
        next.system_prompt_template = prompt.to_owned();
    }
    if let Some(ro) = b.get("readOnly").and_then(Value::as_bool) {
        next.read_only = ro;
    }
    if let Some(topic) = b.get("defaultTopic").and_then(Value::as_str) {
        if !is_role_lane(topic) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!("defaultTopic must resolve to a text lane (got '{topic}')"),
            ));
        }
        next.default_topic = topic.to_owned();
    }
    if let Some(n) = b.get("displayName").and_then(Value::as_str) {
        let n = js_trim(n);
        next.display_name = (!n.is_empty()).then(|| n.to_owned());
    }
    // `null` stores SQL NULL (drizzle), as an absent rule.
    let set = |k: &str, slot: &mut Option<Value>| {
        if let Some(v) = b.get(k) {
            *slot = (!v.is_null()).then(|| v.clone());
        }
    };
    set("spawns", &mut next.spawns);
    set("spawnedBy", &mut next.spawned_by);
    set("limits", &mut next.limits);
    if !builtin {
        let refused = register_problems(&definition_of(&next));
        if !refused.0.is_empty() {
            return Ok(refusal(refused));
        }
    }
    let updated: Option<(String, String, bool)> = sqlx::query_as(
        "UPDATE roles SET updated_at = now(), customized = true, tool_ids = $2::jsonb,
           core_tool_ids = $3::jsonb, critical_rules = $4::jsonb, description = $5,
           system_prompt_template = $6, read_only = $7, default_topic = $8, display_name = $9,
           spawns = $10::jsonb, spawned_by = $11::jsonb, limits = $12::jsonb
         WHERE role = $1 RETURNING tool_ids::text, default_topic, customized",
    )
    .bind(&role)
    .bind(next.tool_ids.to_string())
    .bind(bind_json(next.core_tool_ids.as_ref()))
    .bind(bind_json(next.critical_rules.as_ref()))
    .bind(&next.description)
    .bind(&next.system_prompt_template)
    .bind(next.read_only)
    .bind(&next.default_topic)
    .bind(&next.display_name)
    .bind(bind_json(next.spawns.as_ref()))
    .bind(bind_json(next.spawned_by.as_ref()))
    .bind(bind_json(next.limits.as_ref()))
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some((tools, topic, customized)) = updated else {
        return Ok(status(
            StatusCode::NOT_FOUND,
            &format!("Role row not found: {role}"),
        ));
    };
    tracing::info!(role = %role, by = %user.id, "Role updated");
    Ok(Reply::ok(json!({
        "role": role,
        "toolIds": list(jsonb(Some(tools)).as_ref()).unwrap_or_default(),
        "lane": canonical_topic(&topic),
        "customized": customized,
    })))
}

/// `DELETE /api/roles/{role}`.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(role): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref().filter(|u| u.is_admin) else {
        return Ok(admin_required());
    };
    let db = state.db()?;
    let Some(r) = row(db, &role).await? else {
        return Ok(status(
            StatusCode::NOT_FOUND,
            &format!("Unknown role: {role}"),
        ));
    };
    if r.is_system {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            &format!("'{role}' ships with Octipus and cannot be deleted — edit it instead"),
        ));
    }
    sqlx::query("DELETE FROM roles WHERE role = $1")
        .bind(&role)
        .execute(db)
        .await?;
    tracing::info!(role = %role, by = %user.id, "Role deleted");
    Ok(Reply::ok(json!({ "deleted": role })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(v: &Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn schema_problems_match_zod() {
        let d = def(&json!({
            "id": "x", "systemPrompt": "p", "toolIds": ["y".repeat(65)], "lane": "",
            "displayName": "x".repeat(61), "spawns": ["A"], "criticalRules": ["z".repeat(4001)],
            "limits": { "maxTokens": 5.5, "foo": 1, "maxWallClockMs": 1e9 }
        }));
        assert_eq!(
            schema_problems(&d),
            [
                "displayName: Too big: expected string to have <=60 characters",
                "toolIds.0: Too big: expected string to have <=64 characters",
                "lane: Too small: expected string to have >=1 characters",
                "spawns.0: a role id: lowercase letters, digits, - or _, starting with a letter (2-32)",
                "criticalRules.0: Too big: expected string to have <=4000 characters",
                "limits.maxTokens: Invalid input: expected int, received number",
                "limits.maxWallClockMs: Too big: expected number to be <=86400000",
                "limits: Unrecognized key: \"foo\"",
            ]
        );
        let d = def(
            &json!({ "id": "x", "systemPrompt": " ", "toolIds": [], "lane": "a",
            "limits": { "maxTokens": 999 } }),
        );
        assert_eq!(
            schema_problems(&d),
            [
                "systemPrompt: systemPrompt must not be empty",
                "toolIds: toolIds: at least one tool",
                "limits.maxTokens: Too small: expected number to be >=1000",
            ]
        );
    }

    #[test]
    fn id_rules_and_retired_tools() {
        assert_eq!(
            id_shape_problem("A b").as_deref(),
            Some(
                "role id 'A b' must be 2-32 chars: lowercase letters, digits, - or _, starting with a letter"
            )
        );
        assert!(id_shape_problem("companion").is_some());
        assert!(id_shape_problem("conf-role").is_none());
        assert_eq!(
            new_id_problem("agent").as_deref(),
            Some("role id 'agent' is reserved")
        );
        assert_eq!(
            new_id_problem("vision").as_deref(),
            Some("role id 'vision' is the name of a model lane")
        );
        assert!(is_role_lane("coding") && !is_role_lane("image_generation"));
        assert_eq!(
            without_retired(&[
                "a".into(),
                "gitlab".into(),
                "connector:x".into(),
                "connector_y".into(),
                "connectors".into()
            ]),
            ["a", "connectors"]
        );
        let mut ids = vec!["b-a", "b_a", "b1", "a"];
        ids.sort_by_key(|s| locale_key(s));
        assert_eq!(ids, ["a", "b_a", "b-a", "b1"]);
        assert_eq!(FOLDERS.len(), 16);
        assert_eq!(
            unknown_tool_ids(&["filesystem".into(), "mcp".into(), "nope".into()]),
            ["nope"]
        );
    }
}
