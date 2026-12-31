//! `/api/skills` (src/api/routes/skills.ts, skill-topic-assignments.ts).
//!
//! Native: the registry reads and writes over the Rust skill snapshot
//! ([`super::skill_registry`]): list, one skill (with its usage tick), the
//! usage modes, deletes and personal removals, the topic list and create; the
//! plain JSON exports (`toPortableSkill` in src/skills/markdown.ts) and the
//! topic-assignment writes.
//!
//! Mounted skill reload, portable exports, exchange and proposal actions are native.
//! [`Principal::is_in_person_write`] decides the owner-edit lock.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use axum::http::StatusCode;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{Method, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::DecodedParam;
use super::notes::{body_object, rows, utf16_len};
use super::notifications::query_map;
use super::skill_registry::{Snapshot, is_external};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Native, Principal, Reply, Workspace, guards, js_trim};
use crate::workspace_project::owned;
use octipus_rag::workspace_rule;

/// `skill_topic_assignments` row as Drizzle's `.returning()` gives it.
const TOPIC_JSON: &str = "json_build_object('id', t.id, 'skillId', t.skill_id, 'topic', t.topic,
    'isActive', t.is_active,
    'createdAt', to_char(t.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
    'updatedAt', to_char(t.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text";

/// The skill members `toPortableSkill` reads.
const SKILL_JSON: &str = "json_build_object('name', s.name, 'category', s.category,
    'description', s.description, 'content', s.content, 'principles', s.principles,
    'bestPractices', s.best_practices, 'antiPatterns', s.anti_patterns,
    'frameworks', s.frameworks, 'examplePrompt', s.example_prompt)::text";

/// `visibleTo($1)`: system, own and the user's orgs' skills.
pub(crate) const VISIBLE: &str = "(s.is_system OR s.user_id = $1::uuid
    OR s.org_id IN (SELECT m.org_id FROM org_members m WHERE m.user_id = $1::uuid))";

/// The workspace whose skills a request reaches, besides those that apply to
/// everything: the selected one, or every one with `?allWorkspaces=true` (the
/// Skills page).
pub(crate) fn reach(principal: &Principal, query: Option<&str>) -> Option<String> {
    if query_map(query)
        .get("allWorkspaces")
        .is_some_and(|v| v == "true")
    {
        return None;
    }
    principal.workspace_id().map(str::to_owned)
}

/// The `workspaceId` member of a body: absent, `null` (everything) or a
/// workspace.
#[allow(clippy::option_option)] // absent, null or an id
pub(crate) fn place(b: &Map<String, Value>) -> Result<Option<Option<&str>>, Failure> {
    match b.get("workspaceId") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if is_uuid(s) => Ok(Some(Some(s))),
        Some(_) => Err(Failure::Validation("body".into())),
    }
}

/// Bodies the native handlers parse.
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    (method == Method::PATCH && rest.starts_with('/'))
        || (method == Method::POST && proposal_body(rest))
        || (method == Method::POST
            && matches!(
                rest,
                "/topics"
                    | ""
                    | "/proposals/bulk-reject"
                    | "/exchange/preview"
                    | "/exchange/install"
            ))
}

fn proposal_body(rest: &str) -> bool {
    rest.strip_prefix("/proposals/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(id, action)| !id.is_empty() && matches!(action, "approve" | "merge"))
}

/// `toPortableSkill`: optional members only when set.
fn portable(row: &Value) -> Value {
    let mut out = Map::new();
    for key in ["name", "category", "description"] {
        out.insert(key.into(), row.get(key).cloned().unwrap_or(Value::Null));
    }
    if let Some(Value::String(c)) = row.get("content")
        && !js_trim(c).is_empty()
    {
        out.insert("content".into(), Value::String(c.clone()));
    }
    if let Some(Value::String(e)) = row.get("examplePrompt")
        && !e.is_empty()
    {
        out.insert("examplePrompt".into(), Value::String(e.clone()));
    }
    // ponytail: only a non-empty array counts as set; Node would also keep a
    // non-empty string (`.length`), which only other code could store.
    for key in ["principles", "bestPractices", "antiPatterns", "frameworks"] {
        if let Some(Value::Array(a)) = row.get(key)
            && !a.is_empty()
        {
            out.insert(key.into(), Value::Array(a.clone()));
        }
    }
    Value::Object(out)
}

/// Skill rows by `WHERE {cond}` that the workspace `ws` reaches; `$1` is the
/// user, `$2` the id list and `$3` the workspace.
async fn skill_rows(
    state: &AppState,
    cond: &str,
    order: bool,
    (user, ids, ws): (Option<&str>, Option<&[String]>, Option<&str>),
) -> Result<Vec<Value>, Failure> {
    let order = if order { " ORDER BY s.id" } else { "" };
    let sql = format!(
        "SELECT {SKILL_JSON} FROM skills s
          WHERE ($2::text[] IS NULL OR s.id = ANY($2))
            AND ({cond}) AND {}{order}",
        workspace_rule("s.workspace_id", "$3")
    );
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(user)
        .bind(ids)
        .bind(ws)
        .fetch_all(state.db()?)
        .await?;
    rows(&texts)
}

/// `findByIds` (admin) / `findVisibleByIds` (user), ordered by id;
/// anonymous: the system skills among them, unordered.
async fn by_ids(
    state: &AppState,
    principal: &Principal,
    ids: &[String],
    ws: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    match &principal.user {
        Some(_) if principal.is_admin() => {
            skill_rows(state, "true", true, (None, Some(ids), ws)).await
        }
        Some(u) => skill_rows(state, VISIBLE, true, (Some(&u.id), Some(ids), ws)).await,
        None => skill_rows(state, "s.is_system", false, (None, Some(ids), ws)).await,
    }
}

/// `GET /api/skills/export?ids&format`.
pub(crate) async fn export(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Response, Failure> {
    let q = query_map(raw.as_deref());
    let ws = reach(&principal, raw.as_deref());
    let ws = ws.as_deref();
    let rows = match q.get("ids").filter(|v| !v.is_empty()) {
        Some(ids) => {
            let list: Vec<String> = ids
                .split(',')
                .map(|s| js_trim(s).to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            by_ids(&state, &principal, &list, ws).await?
        }
        // Every custom skill of the user (the system principal: every
        // non-system one), anonymous: system skills; unordered like Node.
        None => match &principal.user {
            Some(u) if u.id == "system" => {
                skill_rows(&state, "NOT s.is_system", false, (None, None, ws)).await?
            }
            Some(u) => {
                let own = "s.user_id = $1::uuid";
                skill_rows(&state, own, false, (Some(&u.id), None, ws)).await?
            }
            None => skill_rows(&state, "s.is_system", false, (None, None, ws)).await?,
        },
    };
    if q.get("format").is_some_and(|format| format == "markdown") {
        let documents: Vec<String> = rows.iter().map(skill_markdown).collect();
        return Ok(markdown_download(
            "skills-export.md",
            documents.join("\n---\n\n"),
        ));
    }
    let skills: Vec<Value> = rows.iter().map(portable).collect();
    Ok(Reply::ok(json!({ "skills": skills })).into_response())
}

/// `GET /api/skills/{id}/export?format`.
pub(crate) async fn export_one(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    RawQuery(raw): RawQuery,
) -> Result<Response, Failure> {
    let ws = reach(&principal, raw.as_deref());
    let rows = by_ids(&state, &principal, &[id], ws.as_deref()).await?;
    let Some(row) = rows.first() else {
        return Ok(
            Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Skill not found" }))
                .into_response(),
        );
    };
    if query_map(raw.as_deref())
        .get("format")
        .is_some_and(|format| format == "markdown")
    {
        let name: String = row["name"]
            .as_str()
            .unwrap_or_default()
            .encode_utf16()
            .map(|code| {
                u8::try_from(code).map_or('_', |byte| {
                    if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
                        char::from(byte)
                    } else {
                        '_'
                    }
                })
            })
            .collect();
        return Ok(markdown_download(
            &format!("{name}.md"),
            skill_markdown(row),
        ));
    }
    Ok(Reply::ok(portable(row)).into_response())
}

fn markdown_download(name: &str, content: String) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "text/markdown; charset=utf-8".to_owned(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        content,
    )
        .into_response()
}

/// `value` as a frontmatter value the import reads back: as it is when that
/// works, else quoted (a JSON string is a YAML one). A `---` would end the
/// frontmatter, so it is never written as such.
fn yaml_scalar(value: &str) -> std::borrow::Cow<'_, str> {
    let plain = format!("---\nk: {value}\n---\n");
    if !value.contains("---")
        && !value.contains('\n')
        && super::skill_registry::frontmatter_value(&plain, "k").as_deref() == Some(value)
    {
        return value.into();
    }
    Value::from(value)
        .to_string()
        .replace("--", "-\\x2d")
        .into()
}

fn skill_markdown(skill: &Value) -> String {
    let name = skill["name"].as_str().unwrap_or_default();
    let category = skill["category"].as_str().unwrap_or("general");
    let description = skill["description"].as_str().unwrap_or_default();
    let mut document = format!(
        "---\nname: {}\ncategory: {}\ndescription: {}\n",
        yaml_scalar(name),
        yaml_scalar(category),
        yaml_scalar(description)
    );
    if let Some(example) = skill["examplePrompt"].as_str().filter(|e| !e.is_empty()) {
        document.extend(["example-prompt: ", &yaml_scalar(example), "\n"]);
    }
    document.push_str("---\n");
    if let Some(content) = skill["content"]
        .as_str()
        .map(js_trim)
        .filter(|content| !content.is_empty())
    {
        document.push('\n');
        document.push_str(content);
        document.push('\n');
        return document;
    }
    for (field, heading) in [
        ("principles", "Principles"),
        ("bestPractices", "Best Practices"),
        ("antiPatterns", "Anti-Patterns"),
        ("frameworks", "Frameworks"),
    ] {
        let Some(items) = skill[field].as_array().filter(|items| !items.is_empty()) else {
            continue;
        };
        document.push_str("\n## ");
        document.push_str(heading);
        document.push('\n');
        if field == "frameworks" {
            document.push_str(
                &items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            document.push('\n');
        } else {
            for item in items.iter().filter_map(Value::as_str) {
                document.push_str("- ");
                document.push_str(item);
                document.push('\n');
            }
        }
    }
    document
}

/// `t.Object({ isActive: t.Optional(t.Boolean()) })` / required for bulk.
fn is_active(b: &Map<String, Value>, required: bool) -> Result<Option<bool>, Failure> {
    match b.get("isActive") {
        Some(Value::Bool(v)) => Ok(Some(*v)),
        None if !required => Ok(None),
        _ => Err(Failure::Validation("body".into())),
    }
}

macro_rules! admin_or_reply {
    ($p:expr) => {
        if let Some(refusal) = guards::admin_denied(&$p) {
            return Ok(Reply::status(refusal.0, refusal.1));
        }
    };
}

/// Dark `POST /api/skills/reload-mounted`: rescan the mounted skill
/// directories (admin only). A failed rescan keeps the last snapshot.
pub(crate) async fn reload_mounted(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    admin_or_reply!(principal);
    let native = native(&state)?;
    Ok(if native.skills().reload(native).await {
        Reply::ok(json!({ "reloaded": true }))
    } else {
        Reply::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "Could not reload mounted skills. Previously loaded skills remain available." }),
        )
    })
}

/// `PATCH /api/skills/topics/{id}`.
pub(crate) async fn topic_update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let active = is_active(&b, false)?;
    admin_or_reply!(principal);
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE skill_topic_assignments AS t
            SET is_active = COALESCE($2, t.is_active),
                updated_at = date_trunc('milliseconds', clock_timestamp())
          WHERE t.id::text = lower($1) RETURNING {TOPIC_JSON}"
    )))
    .bind(&id)
    .bind(active)
    .fetch_optional(state.db()?)
    .await?;
    Ok(match text {
        Some(t) => Reply::ok(rows(&[t])?.remove(0)),
        None => Reply::ok(json!({ "error": "Assignment not found" })),
    })
}

/// `PATCH /api/skills/topics/bulk/{skillId}`: every assignment of the
/// skill's source ids (a mounted skill found in several places has several).
pub(crate) async fn topic_bulk(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(skill_id): DecodedParam,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(active) = is_active(&b, true)? else {
        return Err(Failure::Validation("body".into()));
    };
    admin_or_reply!(principal);
    let ids = snapshot(&state).await?.source_ids(&skill_id);
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE skill_topic_assignments AS t
            SET is_active = $2, updated_at = date_trunc('milliseconds', clock_timestamp())
          WHERE t.skill_id = ANY($1) RETURNING {TOPIC_JSON}"
    )))
    .bind(&ids)
    .bind(active)
    .fetch_all(state.db()?)
    .await?;
    let assignments = rows(&texts)?;
    Ok(Reply::ok(
        json!({ "updated": assignments.len(), "assignments": assignments }),
    ))
}

/// `DELETE /api/skills/topics/{id}`.
pub(crate) async fn topic_delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
) -> Result<Reply, Failure> {
    admin_or_reply!(principal);
    let deleted: Option<i32> = sqlx::query_scalar(
        "DELETE FROM skill_topic_assignments WHERE id::text = lower($1) RETURNING 1",
    )
    .bind(&id)
    .fetch_optional(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "deleted": deleted.is_some() })))
}

// ── registry reads and writes (src/skills/registry.ts) ─────────────────

/// Every `SkillView` column (all but `description_embedding`), in schema order.
const VIEW_JSON: &str = r#"json_build_object('id', s.id, 'name', s.name, 'category', s.category,
    'description', s.description, 'content', s.content, 'principles', s.principles,
    'bestPractices', s.best_practices, 'antiPatterns', s.anti_patterns, 'frameworks', s.frameworks,
    'isSystem', s.is_system, 'userId', s.user_id, 'orgId', s.org_id,
    'workspaceId', s.workspace_id, 'triggers', s.triggers,
    'examplePrompt', s.example_prompt,
    'descriptionHash', s.description_hash, 'alwaysInject', s.always_inject,
    'lastUsedAt', to_char(s.last_used_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'usageCount', s.usage_count,
    'archivedAt', to_char(s.archived_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'curationNotes', s.curation_notes,
    'ownerEditedAt', to_char(s.owner_edited_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'createdAt', to_char(s.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(s.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// [`rows`] of [`VIEW_JSON`]: a skill that declares no example prompt has no
/// key for it.
fn view_rows(texts: &[String]) -> Result<Vec<Value>, Failure> {
    let mut out = rows(texts)?;
    for row in &mut out {
        if row["examplePrompt"].is_null()
            && let Some(row) = row.as_object_mut()
        {
            row.remove("examplePrompt");
        }
    }
    Ok(out)
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

/// The registry's filesystem snapshot (taken on first use).
pub(crate) async fn snapshot(state: &AppState) -> Result<Arc<Snapshot>, Failure> {
    let native = native(state)?;
    Ok(native.skills().snapshot(native).await)
}

fn id_of(v: &Value) -> &str {
    v.get("id").and_then(Value::as_str).unwrap_or_default()
}

/// `hiddenSkillRepository.ids(user)`.
pub(crate) async fn hidden_ids(
    state: &AppState,
    user: Option<&str>,
) -> Result<HashSet<String>, Failure> {
    let Some(user) = user else {
        return Ok(HashSet::new());
    };
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT skill_id FROM hidden_skills WHERE user_id = $1")
            .bind(user)
            .fetch_all(state.db()?)
            .await?;
    Ok(ids.into_iter().collect())
}

/// Drop what the user removed for themselves (any source id of the skill).
fn not_hidden(snap: &Snapshot, hidden: &HashSet<String>, skills: Vec<Value>) -> Vec<Value> {
    skills
        .into_iter()
        .filter(|s| {
            !snap
                .source_ids(id_of(s))
                .iter()
                .any(|id| hidden.contains(id))
        })
        .collect()
}

/// `getAll(owner)`: database skills (visible to the owner; every row for the
/// system user or none) that the workspace `ws` reaches
/// ([`workspace_rule`]), then the mounted ones, minus the owner's removals.
pub(crate) async fn all_skills(
    state: &AppState,
    snap: &Snapshot,
    owner: Option<&str>,
    ws: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    let texts: Vec<String> = match owner.filter(|u| *u != "system") {
        Some(u) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {VIEW_JSON} FROM skills s WHERE {VISIBLE} AND {}",
                workspace_rule("s.workspace_id", "$2")
            )))
            .bind(u)
            .bind(ws)
            .fetch_all(state.db()?)
            .await?
        }
        None => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {VIEW_JSON} FROM skills s WHERE {}",
                workspace_rule("s.workspace_id", "$1")
            )))
            .bind(ws)
            .fetch_all(state.db()?)
            .await?
        }
    };
    let hidden = hidden_ids(state, owner).await?;
    let mut skills = view_rows(&texts)?;
    skills.extend(snap.skills.iter().map(|s| snap.json(s)));
    Ok(not_hidden(snap, &hidden, skills))
}

/// `getByIds(ids, user)`: database rows ordered by id (`findByIds` /
/// `findVisibleByIds`) that the workspace `ws` reaches, then the mounted ones
/// in the order asked.
pub(crate) async fn get_by_ids(
    state: &AppState,
    snap: &Snapshot,
    ids: &[&str],
    user: Option<&str>,
    ws: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    let mut wanted: Vec<String> = vec![];
    for id in ids {
        let id = snap.canonical_id(id).to_owned();
        if !wanted.contains(&id) {
            wanted.push(id);
        }
    }
    let db_ids: Vec<&String> = wanted.iter().filter(|id| !is_external(id)).collect();
    let texts: Vec<String> = if db_ids.is_empty() {
        vec![]
    } else {
        match user.filter(|u| *u != "system") {
            Some(u) => sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {VIEW_JSON} FROM skills s WHERE s.id = ANY($2) AND {VISIBLE} AND {} ORDER BY s.id",
                workspace_rule("s.workspace_id", "$3")
            )))
            .bind(u)
            .bind(&db_ids)
            .bind(ws)
            .fetch_all(state.db()?)
            .await?,
            None => {
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT {VIEW_JSON} FROM skills s WHERE s.id = ANY($1) AND {} ORDER BY s.id",
                    workspace_rule("s.workspace_id", "$2")
                )))
                .bind(&db_ids)
                .bind(ws)
                .fetch_all(state.db()?)
                .await?
            }
        }
    };
    let hidden = hidden_ids(state, user).await?;
    let mut skills = view_rows(&texts)?;
    skills.extend(
        wanted
            .iter()
            .filter(|id| is_external(id))
            .filter_map(|id| snap.get(id))
            .map(|s| snap.json(s)),
    );
    Ok(not_hidden(snap, &hidden, skills))
}

/// `registry.get(id, user)`, from the workspace `ws`.
pub(crate) async fn registry_get(
    state: &AppState,
    snap: &Snapshot,
    id: &str,
    user: Option<&str>,
    ws: Option<&str>,
) -> Result<Option<Value>, Failure> {
    Ok(get_by_ids(state, snap, &[id], user, ws)
        .await?
        .into_iter()
        .next())
}

fn status(code: StatusCode, error: &str) -> Reply {
    Reply::status(code, json!({ "error": error }))
}

fn not_authenticated() -> Reply {
    status(StatusCode::UNAUTHORIZED, "Not authenticated")
}

/// `GET /api/skills?allWorkspaces`: what the user sees, with the Skills
/// page's flags.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let snap = snapshot(&state).await?;
    let user = principal.user.as_ref();
    let owner = user.map(|u| u.id.as_str());
    let ws = reach(&principal, raw.as_deref());
    let found = all_skills(&state, &snap, owner, ws.as_deref()).await?;
    let skills: Vec<Value> = found
        .into_iter()
        .filter(|s| user.is_some() || s["isSystem"] == true)
        .map(|mut s| {
            let mounted = is_external(id_of(&s));
            let system = s["isSystem"] == true;
            let own = s["userId"].as_str().is_some_and(|u| Some(u) == owner);
            let org = !s["orgId"].is_null();
            let admin = user.is_some_and(|u| u.is_admin);
            if let Value::Object(m) = &mut s {
                m.insert("mounted".into(), mounted.into());
                m.insert(
                    "canEdit".into(),
                    (user.is_some() && !mounted && (admin || (!system && own))).into(),
                );
                m.insert(
                    "canMove".into(),
                    (own && !mounted && !system && !org).into(),
                );
                m.insert(
                    "canDelete".into(),
                    (user.is_some() && (system || admin || own || org)).into(),
                );
                m.insert(
                    "removeOnly".into(),
                    (system || mounted || (org && !own)).into(),
                );
            }
            s
        })
        .collect();
    Ok(Reply::ok(json!({ "skills": skills })))
}

/// `GET /api/skills/{id}`: one skill; loading a database skill's body counts
/// as its use (the MCP `get_skill`).
pub(crate) async fn one(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let snap = snapshot(&state).await?;
    let user = principal.user.as_ref().map(|u| u.id.as_str());
    let ws = reach(&principal, raw.as_deref());
    let skill = registry_get(&state, &snap, &id, user, ws.as_deref())
        .await?
        .filter(|s| user.is_some() || s["isSystem"] == true);
    let Some(skill) = skill else {
        return Ok(status(StatusCode::NOT_FOUND, "Skill not found"));
    };
    if !is_external(id_of(&skill)) {
        native(&state)?
            .skills()
            .record_usage(state.db()?, &[id_of(&skill).to_owned()]);
    }
    Ok(Reply::ok(skill))
}

/// The owner and workspace of a personal chat the principal reaches by id
/// (`scopedRepos(principal).sessions.findById`); a space principal has no
/// personal door (Node throws).
async fn session_owner(
    state: &AppState,
    principal: &Principal,
    id: &str,
) -> Result<Option<(String, Option<String>)>, Failure> {
    let ws = match &principal.workspace {
        Some(Workspace::Shared { .. }) => {
            return Err(Failure::internal(
                "Personal repositories reached with a space principal",
            ));
        }
        Some(Workspace::Personal { id }) => Some(id.clone()),
        None => None,
    };
    if !is_uuid(id) {
        return Ok(None);
    }
    let owner_filter = if principal.is_admin() {
        "TRUE"
    } else {
        "s.user_id = $1::uuid"
    };
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.user_id::text, s.workspace_id::text FROM sessions s
          WHERE s.id = $3::uuid AND ($1::uuid IS NOT NULL) AND {owner_filter}
            AND ($2::uuid IS NULL OR s.workspace_id = $2::uuid OR s.workspace_id IS NULL)
            AND (s.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw
                 WHERE pw.id = s.workspace_id AND pw.kind = 'personal'))
            AND s.kind = 'chat' LIMIT 1"
    )))
    .bind(principal.user.as_ref().map(|u| u.id.clone()))
    .bind(ws)
    .bind(id)
    .fetch_optional(state.db()?)
    .await?)
}

/// A stored choice: the skill's canonical id, the session or workspace it is
/// for (neither: every chat) and its mode.
struct Choice {
    skill: String,
    scope: String,
    workspace: Option<String>,
    mode: String,
}

/// Every default of `owner`, and the choices of `session`.
async fn choices(
    state: &AppState,
    snap: &Snapshot,
    owner: &str,
    session: Option<&str>,
) -> Result<Vec<Choice>, Failure> {
    let rows: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT skill_id, scope, workspace_id::text, mode FROM skill_selections
          WHERE user_id = $1 AND (scope = '' OR scope = $2 OR workspace_id IS NOT NULL)
          ORDER BY skill_id, scope",
    )
    .bind(owner)
    .bind(session)
    .fetch_all(state.db()?)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(skill, scope, workspace, mode)| Choice {
            skill: snap.canonical_id(&skill).to_owned(),
            scope,
            workspace,
            mode,
        })
        .collect())
}

/// `getSkillModes`: the defaults for everything, those of the workspace `ws`
/// over them, then the session's choices, by skill in first-seen order.
fn modes_of(choices: &[Choice], ws: Option<&str>) -> Vec<(String, String)> {
    let mut modes: Vec<(String, String)> = vec![];
    let rank = |c: &Choice| match &c.workspace {
        Some(w) => (Some(w.as_str()) == ws).then_some(1),
        None if c.scope.is_empty() => Some(0),
        None => Some(2),
    };
    for wanted in 0..3 {
        for c in choices.iter().filter(|c| rank(c) == Some(wanted)) {
            match modes.iter_mut().find(|(k, _)| *k == c.skill) {
                Some(entry) => entry.1.clone_from(&c.mode),
                None => modes.push((c.skill.clone(), c.mode.clone())),
            }
        }
    }
    modes
}

/// Which of `ids` are skills of a workspace that `ws` does not reach: a
/// choice of one is no missing skill there, it just does not count.
async fn elsewhere(
    state: &AppState,
    ids: &[&str],
    ws: Option<&str>,
) -> Result<HashSet<String>, Failure> {
    let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT s.id FROM skills s WHERE s.id = ANY($1) AND NOT ({})",
        workspace_rule("s.workspace_id", "$2")
    )))
    .bind(ids)
    .bind(ws)
    .fetch_all(state.db()?)
    .await?;
    Ok(found.into_iter().collect())
}

/// The skills that are not on Automatic for `owner` in `session`, a chat of
/// the workspace `ws`, with their mode.
pub(crate) async fn skill_modes(
    state: &AppState,
    snap: &Snapshot,
    owner: &str,
    session: Option<&str>,
    ws: Option<&str>,
) -> Result<Vec<(String, String)>, Failure> {
    let mut modes = modes_of(&choices(state, snap, owner, session).await?, ws);
    let ids: Vec<&str> = modes.iter().map(|(id, _)| id.as_str()).collect();
    let elsewhere = elsewhere(state, &ids, ws).await?;
    modes.retain(|(id, _)| !elsewhere.contains(id));
    Ok(modes)
}

/// `GET /api/skills/usage?sessionId&allWorkspaces`.
pub(crate) async fn usage(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let session = q.get("sessionId").map(String::as_str);
    if session.is_some_and(|s| !is_uuid(s)) {
        return Err(Failure::Validation("query".into()));
    }
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let mut owner = user.id.clone();
    let mut ws = principal.workspace_id().map(str::to_owned);
    let mut reached = reach(&principal, raw.as_deref());
    if let Some(id) = session {
        match session_owner(&state, &principal, id).await? {
            Some((o, of)) => {
                owner = o;
                reached.clone_from(&of);
                ws = of;
            }
            None => return Ok(status(StatusCode::NOT_FOUND, "Session not found")),
        }
    }
    let snap = snapshot(&state).await?;
    let choices = choices(&state, &snap, &owner, session).await?;
    let modes = modes_of(&choices, ws.as_deref());
    let available = all_skills(&state, &snap, Some(&owner), reached.as_deref()).await?;
    let entry =
        |id: &str, of_workspace: &Value, name: &Value, description: &Value, available: bool| {
            let of = || choices.iter().filter(|c| c.skill == id);
            let mode = modes.iter().find(|(k, _)| k == id);
            json!({ "id": id, "name": name, "description": description, "workspaceId": of_workspace,
            "mode": mode.map_or("automatic", |(_, m)| m.as_str()), "available": available,
            "alwaysEverywhere": of().any(|c| c.scope.is_empty()),
            "alwaysWorkspaceIds": of().filter_map(|c| c.workspace.as_deref()).collect::<Vec<_>>() })
        };
    let mut skills: Vec<Value> = available
        .iter()
        .map(|s| {
            entry(
                id_of(s),
                &s["workspaceId"],
                &s["name"],
                &s["description"],
                true,
            )
        })
        .collect();
    // Deleted or unmounted pins remain removable rather than silently disappearing.
    let mut missing: Vec<&str> = vec![];
    for c in &choices {
        let shown = missing.contains(&c.skill.as_str());
        if !shown && !available.iter().any(|s| id_of(s) == c.skill) {
            missing.push(&c.skill);
        }
    }
    let elsewhere = elsewhere(&state, &missing, reached.as_deref()).await?;
    for id in missing.into_iter().filter(|id| !elsewhere.contains(*id)) {
        let text = "This selected skill is unavailable. Choose Automatic to continue without it.";
        skills.push(entry(id, &Value::Null, &id.into(), &text.into(), false));
    }
    // `workspaceId`: whose choices count here; a chat may be in no workspace.
    Ok(Reply::ok(json!({ "skills": skills, "workspaceId": ws })))
}

/// The `PATCH /api/skills/usage` body schema.
fn usage_body(b: &Map<String, Value>) -> Result<(String, String, Target), Failure> {
    let invalid = || Failure::Validation("body".into());
    let skill = match b.get("skillId") {
        Some(Value::String(s)) if (1..=512).contains(&utf16_len(s)) => s.clone(),
        _ => return Err(invalid()),
    };
    let mode = match b.get("mode") {
        Some(Value::String(m)) if ["automatic", "always", "session"].contains(&m.as_str()) => {
            m.clone()
        }
        _ => return Err(invalid()),
    };
    let id = |key: &str| match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if is_uuid(s) => Ok(Some(s.to_lowercase())),
        Some(_) => Err(invalid()),
    };
    let target = match (id("sessionId")?, id("workspaceId")?) {
        (None, None) => Target::Everything,
        (Some(s), None) => Target::Session(s),
        (chat, Some(id)) => Target::Workspace { id, chat },
    };
    Ok((skill, mode, target))
}

/// What a choice is for.
enum Target {
    Everything,
    Session(String),
    /// Every chat of the workspace; `chat` is the one it is set from, whose
    /// own choice it takes the place of.
    Workspace {
        id: String,
        chat: Option<String>,
    },
}

/// `PATCH /api/skills/usage`: the user's mode for a skill, as a default for
/// every chat or for those of one workspace, or for one chat
/// (`skillSelectionRepository.set`).
pub(crate) async fn set_usage(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let (skill_id, mode, target) = usage_body(&body_object(&bytes)?)?;
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let owner = user.id.clone();
    let mut ws = reach(&principal, raw.as_deref());
    let chat = match &target {
        Target::Session(id) => Some(id),
        Target::Workspace { chat, .. } => chat.as_ref(),
        Target::Everything => None,
    };
    if let Some(id) = chat {
        let Some((chat_owner, of)) = session_owner(&state, &principal, id).await? else {
            return Ok(status(StatusCode::NOT_FOUND, "Session not found"));
        };
        ws = of;
        // Admins may read another user's chat, but never change that user's skill defaults.
        if chat_owner != owner {
            return Ok(status(
                StatusCode::FORBIDDEN,
                "Only the chat owner can change its skills",
            ));
        }
    }
    if mode == "session" && !matches!(target, Target::Session(_)) {
        return Ok(status(StatusCode::BAD_REQUEST, "A session is required"));
    }
    if let Target::Workspace { id, chat } = &target {
        if !owned(state.db()?, &owner, id).await? || (chat.is_some() && ws.as_ref() != Some(id)) {
            return Ok(status(StatusCode::NOT_FOUND, "Workspace not found"));
        }
        ws = Some(id.clone());
    }
    let snap = snapshot(&state).await?;
    let skill_id = snap.canonical_id(&skill_id).to_owned();
    if mode != "automatic"
        && !all_skills(&state, &snap, Some(&owner), ws.as_deref())
            .await?
            .iter()
            .any(|s| id_of(s) == skill_id)
    {
        return Ok(status(StatusCode::NOT_FOUND, "Skill not found"));
    }
    let aliases = snap.source_ids(&skill_id);
    write_selection(
        state.db()?,
        &owner,
        &skill_id,
        &mode,
        &target,
        principal.workspace_id(),
        &aliases,
    )
    .await?;
    Ok(Reply::ok(json!({ "saved": true })))
}

/// `HELP` of src/skills/selection-command.ts.
const SELECTION_HELP: &str = "Skills: /skills [list] | /skills <id or name> always|session|auto | /skills <id or name> auto --global | /skills <id or name> always|auto --workspace\nAlways is your default for all chats, with --workspace for those of this workspace. Session and auto override it only in this chat. Changes apply to new turns and agents.";

/// `handleSkillSelectionCommand`: the `/skills` command of every chat
/// client.
///
/// # Errors
/// A database failure (the command answers Node's handler-threw text).
#[allow(clippy::too_many_lines)] // one Node function, kept whole for review against it
pub(crate) async fn selection_command(
    state: &AppState,
    user: &str,
    session: Option<&str>,
    workspace: Option<&str>,
    raw: &str,
) -> Result<String, Failure> {
    static PICK: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(r"(?i)^(.*?)\s+(always|session|auto|automatic)$").ok());
    // Channel clients use ids like 'telegram-123'; only uuids name a session row.
    let session = session.filter(|s| is_uuid(s));
    let args = crate::pipeline::js_trim(raw);
    if args == "help" || args == "--help" {
        return Ok(SELECTION_HELP.into());
    }
    let (input, global, only_here) = if let Some(rest) = args.strip_suffix(" --global") {
        (rest, true, false)
    } else if let Some(rest) = args.strip_suffix(" --workspace") {
        (rest, false, true)
    } else {
        (args, false, false)
    };
    let input = crate::pipeline::js_trim(input);
    let pick = PICK
        .as_ref()
        .ok_or_else(|| Failure::internal("skill pick pattern"))?
        .captures(input);
    if !input.is_empty() && input != "list" && pick.is_none() {
        return Ok(SELECTION_HELP.into());
    }
    // Never allow a command to write another user's session, even with a guessed id.
    // A chat decides the workspace, also when another one is selected.
    let mut ws = workspace.map(str::to_owned);
    if let Some(id) = session {
        let row: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT user_id::text, kind, workspace_id::text FROM sessions WHERE id = $1::uuid",
        )
        .bind(id)
        .fetch_optional(state.db()?)
        .await?;
        match row {
            Some((owner, kind, of)) if owner == user && kind != "room" => ws = of,
            _ => return Ok("Session not found. Start or select a chat first.".into()),
        }
    }
    let ws = ws.as_deref();
    let snap = snapshot(state).await?;
    let available = all_skills(state, &snap, Some(user), ws).await?;
    let pinned = session.filter(|_| !global && !only_here);
    let modes = skill_modes(state, &snap, user, pinned, ws).await?;
    let mode_of = |id: &str| modes.iter().find(|(k, _)| k == id).map(|(_, m)| m.as_str());
    let Some(pick) = pick else {
        let mut rows: Vec<String> = available
            .iter()
            .map(|s| {
                format!(
                    "{} — {} [{}]",
                    id_of(s),
                    s["name"].as_str().unwrap_or_default(),
                    mode_of(id_of(s)).unwrap_or("automatic")
                )
            })
            .collect();
        for (id, mode) in &modes {
            if !available.iter().any(|s| id_of(s) == id) {
                rows.push(format!("{id} — unavailable [{mode}]"));
            }
        }
        let list = if rows.is_empty() {
            "No skills available.".to_owned()
        } else {
            rows.join("\n")
        };
        return Ok(format!("{SELECTION_HELP}\n\n{list}"));
    };
    let quoted = |c: char| c == '\'' || c == '"';
    let name = pick.get(1).map_or("", |m| m.as_str());
    let name = name.strip_prefix(quoted).unwrap_or(name);
    let name = name.strip_suffix(quoted).unwrap_or(name);
    let mode = match pick.get(2).map(|m| m.as_str().to_lowercase()).as_deref() {
        Some("auto" | "automatic") => "automatic",
        Some("always") => "always",
        _ => "session",
    };
    if mode == "session" && (global || only_here || session.is_none()) {
        return Ok(
            "This session requires an active chat and cannot use --global or --workspace.".into(),
        );
    }
    let own_workspace = match ws {
        Some(w) if only_here && owned(state.db()?, user, w).await? => Some(w.to_owned()),
        _ if only_here => return Ok("This chat has no workspace of your own.".into()),
        _ => None,
    };
    let canonical = snap.canonical_id(name);
    let mut found: Vec<&Value> = available.iter().filter(|s| id_of(s) == canonical).collect();
    if found.is_empty() {
        let lower = name.to_lowercase();
        found = available
            .iter()
            .filter(|s| s["name"].as_str().unwrap_or_default().to_lowercase() == lower)
            .collect();
        // The skill of this workspace goes before a general one of that name.
        if ws.is_some() && found.iter().any(|s| !s["workspaceId"].is_null()) {
            found.retain(|s| !s["workspaceId"].is_null());
        }
    }
    if found.len() > 1 {
        return Ok("More than one skill has that name. Use the id from /skills.".into());
    }
    let skill_id = match found.first() {
        Some(s) => id_of(s).to_owned(),
        None if mode == "automatic" && mode_of(name).is_some() => name.to_owned(),
        None => {
            return Ok(format!(
                "Skill not found: {name}. Use /skills to list available ids."
            ));
        }
    };
    let target = match (own_workspace, session) {
        (Some(id), chat) => Target::Workspace {
            id,
            chat: chat.map(str::to_owned),
        },
        (None, Some(s)) if !global => Target::Session(s.to_owned()),
        _ => Target::Everything,
    };
    write_selection(
        state.db()?,
        user,
        &skill_id,
        mode,
        &target,
        ws,
        &snap.source_ids(&skill_id),
    )
    .await?;
    let label = match (mode, &target) {
        ("always", Target::Workspace { .. }) => "Always (chats of this workspace)",
        ("always", _) => "Always (all your chats)",
        ("session", _) => "This session",
        (_, Target::Workspace { .. }) => "Automatic (this workspace)",
        (_, Target::Everything) => "Automatic (default)",
        (_, Target::Session(_)) => "Automatic (this session)",
    };
    let shown = found
        .first()
        .and_then(|s| s["name"].as_str())
        .unwrap_or(&skill_id);
    Ok(format!(
        "{shown}: {label}. Applies to new turns and agents."
    ))
}

/// `skillSelectionRepository.set(user, skill, mode, session, aliases)`.
/// Always for everything takes the place of Always for single workspaces and
/// of this chat's choice; Always for one workspace takes the place of Always
/// for everything, and of the choice of the chat it is set from. Automatic removes a default, for everything also that of
/// `current`, the workspace the user is in.
async fn write_selection(
    db: &sqlx::PgPool,
    owner: &str,
    skill_id: &str,
    mode: &str,
    target: &Target,
    current: Option<&str>,
    aliases: &[String],
) -> Result<(), sqlx::Error> {
    let of = |w: &str| format!("workspace:{w}");
    let always = mode == "always";
    let mut gone = vec![String::new()];
    let mut every_workspace = false;
    let written = match target {
        Target::Everything if always => {
            every_workspace = true;
            Some((String::new(), None))
        }
        Target::Everything => {
            gone.extend(current.map(of));
            None
        }
        Target::Workspace { id: w, chat } => {
            if !always {
                gone.clear();
            }
            gone.push(of(w));
            gone.extend(chat.clone());
            always.then(|| (of(w), Some(w.as_str())))
        }
        Target::Session(s) => {
            gone.push(s.clone());
            if always {
                every_workspace = true;
                Some((String::new(), None))
            } else {
                gone.remove(0);
                Some((s.clone(), None))
            }
        }
    };
    let mut tx = db.begin().await?;
    sqlx::query(
        "DELETE FROM skill_selections WHERE user_id = $1 AND (skill_id = $2 OR skill_id = ANY($3))
            AND (scope = ANY($4) OR ($5 AND workspace_id IS NOT NULL))",
    )
    .bind(owner)
    .bind(skill_id)
    .bind(aliases)
    .bind(&gone)
    .bind(every_workspace)
    .execute(&mut *tx)
    .await?;
    if let Some((scope, workspace)) = written {
        sqlx::query(
            "INSERT INTO skill_selections (user_id, skill_id, scope, mode, workspace_id)
             VALUES ($1, $2, $3, $4, $5::uuid)
             ON CONFLICT (user_id, scope, skill_id) DO UPDATE SET mode = $4",
        )
        .bind(owner)
        .bind(skill_id)
        .bind(&scope)
        .bind(mode)
        .bind(workspace)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// The whole `skills` row as Drizzle's `.returning()` gives it: the view
/// columns plus `descriptionEmbedding` (pgvector text is a JSON array), without
/// `examplePrompt`, which only the list and get answers carry.
pub(crate) fn row_json() -> String {
    let view = VIEW_JSON.replacen("'examplePrompt', s.example_prompt,", "", 1);
    view.replacen(
        "'descriptionHash'",
        "'descriptionEmbedding', s.description_embedding::text::json, 'descriptionHash'",
        1,
    )
}

const TEXT_FIELDS: [&str; 4] = ["name", "description", "category", "content"];
const ARRAY_FIELDS: [&str; 4] = ["principles", "bestPractices", "antiPatterns", "frameworks"];

/// The create (`required`: name and description, plus `id`) and edit body
/// schemas: optional strings and string arrays, other members ignored.
fn skill_fields(b: &Map<String, Value>, create: bool) -> Result<(), Failure> {
    let invalid = || Failure::Validation("body".into());
    let strings: &[&str] = if create {
        &["id", "name", "description", "category", "content"]
    } else {
        &TEXT_FIELDS
    };
    for key in strings {
        match b.get(*key) {
            None if create && (*key == "name" || *key == "description") => return Err(invalid()),
            None | Some(Value::String(_)) => {}
            Some(_) => return Err(invalid()),
        }
    }
    for key in ARRAY_FIELDS {
        match b.get(key) {
            None => {}
            Some(Value::Array(a)) if a.iter().all(Value::is_string) => {}
            Some(_) => return Err(invalid()),
        }
    }
    Ok(())
}

/// A string member checked by [`skill_fields`].
fn text<'a>(b: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    b.get(key).and_then(Value::as_str)
}

/// An array member checked by [`skill_fields`], as jsonb text.
fn array(b: &Map<String, Value>, key: &str) -> Option<String> {
    b.get(key).map(Value::to_string)
}

/// Whether `ws` is `user`'s own personal workspace, which then stays so until
/// the end of the transaction: a deletion or a change of owner waits, or was
/// first and the answer is no.
pub(crate) async fn held(
    tx: &mut sqlx::PgConnection,
    user: &str,
    ws: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid AND kind = 'personal'
          FOR SHARE",
    )
    .bind(ws)
    .bind(user)
    .fetch_optional(tx)
    .await
    .map(|row| row.is_some())
}

/// `POST /api/skills`: a custom skill of the user, for everything or for one
/// workspace (`workspaceId`); created in person it is locked against learning
/// patches (`ownerEditedAt`).
pub(crate) async fn create_skill(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    skill_fields(&b, true)?;
    let ws = place(&b)?.flatten();
    let Some(user) = principal.user.as_ref() else {
        // Node answers 200 here.
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let mut tx = state.db()?.begin().await?;
    if let Some(ws) = ws
        && !held(&mut tx, &user.id, ws).await?
    {
        return Ok(status(StatusCode::NOT_FOUND, "Workspace not found"));
    }
    let empty = || "[]".to_owned();
    let row: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO skills AS s (id, name, category, description, content, principles,
            best_practices, anti_patterns, frameworks, is_system, user_id, owner_edited_at, workspace_id)
         VALUES (COALESCE($1, gen_random_uuid()::text), $2, $3, $4, $5, $6::jsonb, $7::jsonb,
            $8::jsonb, $9::jsonb, false, $10::uuid, CASE WHEN $11 THEN now() END,
            $12::uuid)
         RETURNING {}",
        row_json()
    )))
    .bind(text(&b, "id"))
    .bind(text(&b, "name"))
    .bind(text(&b, "category").unwrap_or("general"))
    .bind(text(&b, "description"))
    .bind(text(&b, "content").unwrap_or_default())
    .bind(array(&b, "principles").unwrap_or_else(empty))
    .bind(array(&b, "bestPractices").unwrap_or_else(empty))
    .bind(array(&b, "antiPatterns").unwrap_or_else(empty))
    .bind(array(&b, "frameworks").unwrap_or_else(empty))
    .bind(&user.id)
    .bind(principal.is_in_person_write())
    .bind(ws)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Reply::ok(rows(&[row])?.remove(0)))
}

/// `PATCH /api/skills/{id}`: `updateSkill` (src/skills/update.ts). A name or
/// description change drops the embedding for the backfill; the owner editing
/// in person stamps `ownerEditedAt`. `workspaceId` moves an own skill to one
/// workspace or, as `null`, to everything; that is no edit of its text.
#[allow(clippy::too_many_lines)] // one request, checked in the order of its answers
pub(crate) async fn update_skill(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    skill_fields(&b, false)?;
    let moved = place(&b)?;
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    if js_trim(&id).is_empty() {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            "skill_id must be a non-empty string",
        ));
    }
    // ponytail: Node re-reads the user row here; the derive read it (active,
    // admin flag) for this request already.
    if is_external(&id) {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            "Mounted skills are read-only in Octipus. Update the source SKILL.md and use Reload mounted skills.",
        ));
    }
    let existing: Option<(Option<String>, bool, String, String, bool)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT user_id::text, is_system, name, description, org_id IS NOT NULL FROM skills
              WHERE id = $1 AND {} LIMIT 1",
            workspace_rule("workspace_id", "$2")
        )))
        .bind(&id)
        .bind(reach(&principal, raw.as_deref()))
        .fetch_optional(state.db()?)
        .await?;
    let Some((row_owner, is_system, name, description, shared)) = existing else {
        return Ok(status(StatusCode::NOT_FOUND, "Skill not found"));
    };
    let own = row_owner.as_deref() == Some(user.id.as_str());
    if !user.is_admin && (is_system || !own) {
        return Ok(status(
            StatusCode::FORBIDDEN,
            "Not authorized to update this skill",
        ));
    }
    for key in TEXT_FIELDS {
        if key != "content" && text(&b, key).is_some_and(|v| js_trim(v).is_empty()) {
            return Ok(status(
                StatusCode::BAD_REQUEST,
                &format!("{key} must not be empty"),
            ));
        }
    }
    let edited = TEXT_FIELDS
        .iter()
        .chain(&ARRAY_FIELDS)
        .any(|k| b.contains_key(*k));
    if !edited && moved.is_none() {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            "Provide at least one skill field to update",
        ));
    }
    if let Some(to) = moved {
        if !own {
            return Ok(status(
                StatusCode::FORBIDDEN,
                "Only its owner can choose where a skill applies",
            ));
        }
        if to.is_some() && (is_system || shared) {
            return Ok(status(
                StatusCode::CONFLICT,
                "A shared skill applies to every workspace. Set it to Always for one workspace instead.",
            ));
        }
    }
    let mut tx = state.db()?.begin().await?;
    if let Some(Some(ws)) = moved {
        if !held(&mut tx, &user.id, ws).await? {
            return Ok(status(StatusCode::NOT_FOUND, "Workspace not found"));
        }
        // The skill first, then its choices, as a deletion does it.
        let there: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM skills WHERE id = $1 FOR UPDATE")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await?;
        if there.is_none() {
            return Ok(status(StatusCode::NOT_FOUND, "Skill not found"));
        }
        // Choices made where it no longer applies go with the move.
        sqlx::query(
            "DELETE FROM skill_selections c WHERE c.skill_id = $1 AND (c.workspace_id <> $2::uuid
                OR (c.workspace_id IS NULL AND EXISTS (SELECT 1 FROM sessions s
                     WHERE s.id::text = c.scope AND s.workspace_id <> $2::uuid)))",
        )
        .bind(&id)
        .bind(ws)
        .execute(&mut *tx)
        .await?;
    }
    let reembed = text(&b, "name").is_some_and(|v| v != name)
        || text(&b, "description").is_some_and(|v| v != description);
    let row: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE skills s SET name = COALESCE($2, name), description = COALESCE($3, description),
            category = COALESCE($4, category), content = COALESCE($5, content),
            principles = COALESCE($6::jsonb, principles),
            best_practices = COALESCE($7::jsonb, best_practices),
            anti_patterns = COALESCE($8::jsonb, anti_patterns),
            frameworks = COALESCE($9::jsonb, frameworks),
            owner_edited_at = CASE WHEN $10 THEN now() ELSE owner_edited_at END,
            description_embedding = CASE WHEN $11 THEN NULL ELSE description_embedding END,
            description_hash = CASE WHEN $11 THEN NULL ELSE description_hash END,
            workspace_id = CASE WHEN $12 THEN $13::uuid ELSE workspace_id END,
            updated_at = now()
         WHERE id = $1 RETURNING {}",
        row_json()
    )))
    .bind(&id)
    .bind(text(&b, "name"))
    .bind(text(&b, "description"))
    .bind(text(&b, "category"))
    .bind(text(&b, "content"))
    .bind(array(&b, "principles"))
    .bind(array(&b, "bestPractices"))
    .bind(array(&b, "antiPatterns"))
    .bind(array(&b, "frameworks"))
    .bind(principal.is_in_person_write() && own && edited)
    .bind(reembed)
    .bind(moved.is_some())
    .bind(moved.flatten())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(status(StatusCode::NOT_FOUND, "Skill not found"));
    };
    if moved.is_some() {
        super::skill_proposals::follow_skill(&mut tx, &id).await?;
    }
    tx.commit().await?;
    Ok(Reply::ok(rows(&[row])?.remove(0)))
}

/// `DELETE /api/skills/{id}`: a shared, system or mounted skill is removed
/// for the user only (`hiddenSkillRepository.hide`); an own one is deleted.
pub(crate) async fn delete_skill(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let owner = user.id.as_str();
    let snap = snapshot(&state).await?;
    let ws = reach(&principal, raw.as_deref());
    let Some(existing) = registry_get(&state, &snap, &id, Some(owner), ws.as_deref()).await? else {
        return Ok(status(StatusCode::NOT_FOUND, "Skill not found"));
    };
    let id = id_of(&existing);
    let row_owner = existing["userId"].as_str();
    let mut tx = state.db()?.begin().await?;
    if existing["isSystem"] == true
        || is_external(id)
        || (!existing["orgId"].is_null() && row_owner != Some(owner))
    {
        let mut ids = snap.source_ids(id);
        ids.dedup();
        sqlx::query(
            "INSERT INTO hidden_skills (user_id, skill_id) SELECT $1, unnest($2::text[])
             ON CONFLICT DO NOTHING",
        )
        .bind(owner)
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        // Removing a skill also removes this user's defaults and all session pins.
        sqlx::query("DELETE FROM skill_selections WHERE user_id = $1 AND skill_id = ANY($2)")
            .bind(owner)
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(Reply::ok(json!({ "deleted": true, "removal": "personal" })));
    }
    if !user.is_admin && row_owner != Some(owner) {
        return Ok(status(StatusCode::FORBIDDEN, "Not authorized"));
    }
    let gone: Option<crate::selected_skills::Had> = sqlx::query_as(
        "DELETE FROM skills WHERE id = $1
         RETURNING id, name, user_id::text AS owner, org_id::text AS org",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let deleted = gone.is_some();
    if let Some(gone) = gone {
        crate::selected_skills::drop_lost(&mut tx, &[gone], None, Some(owner)).await?;
    }
    tx.commit().await?;
    Ok(Reply::ok(
        json!({ "deleted": deleted, "removal": "deleted" }),
    ))
}

/// `GET /api/skills/topics?topic&skillId`: every assignment (an empty filter
/// is none), for a non-admin only those of skills they see. An administrator
/// sees other people's too, but of their own skills only those reached here.
pub(crate) async fn topics(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let q = query_map(raw.as_deref());
    let topic = q.get("topic").filter(|t| !t.is_empty());
    let skill = q.get("skillId").filter(|t| !t.is_empty());
    let snap = snapshot(&state).await?;
    let ids = skill.map(|s| snap.source_ids(s));
    let mut filters = vec![];
    if topic.is_some() {
        filters.push(format!("t.topic = ${}", filters.len() + 1));
    }
    if ids.is_some() {
        filters.push(format!("t.skill_id = ANY(${})", filters.len() + 1));
    }
    let filter = if filters.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", filters.join(" AND "))
    };
    let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        r#"SELECT json_build_object('id', t.id, 'skillId', t.skill_id, 'skillName', s.name,
            'topic', t.topic, 'isActive', t.is_active,
            'createdAt', to_char(t.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
            'updatedAt', to_char(t.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text
          FROM skill_topic_assignments t LEFT JOIN skills s ON t.skill_id = s.id{filter}"#
    )));
    if let Some(t) = topic {
        query = query.bind(t);
    }
    if let Some(ids) = &ids {
        query = query.bind(ids);
    }
    let texts: Vec<String> = query.fetch_all(state.db()?).await?;
    let mut assignments = rows(&texts)?;
    let ws = reach(&principal, raw.as_deref());
    if principal.is_admin() {
        let hidden: HashSet<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT s.id FROM skills s WHERE s.user_id = $1::uuid AND NOT ({})",
            workspace_rule("s.workspace_id", "$2")
        )))
        .bind(&user.id)
        .bind(&ws)
        .fetch_all(state.db()?)
        .await?
        .into_iter()
        .collect();
        assignments.retain(|a| a["skillId"].as_str().is_none_or(|id| !hidden.contains(id)));
    } else {
        // Another user's private skill stays invisible, name included.
        let visible: HashSet<String> = all_skills(&state, &snap, Some(&user.id), ws.as_deref())
            .await?
            .iter()
            .flat_map(|s| snap.source_ids(id_of(s)))
            .collect();
        assignments.retain(|a| a["skillId"].as_str().is_some_and(|id| visible.contains(id)));
    }
    for a in &mut assignments {
        let raw_id = a["skillId"].as_str().unwrap_or_default().to_owned();
        let canonical = snap.canonical_id(&raw_id).to_owned();
        if a["skillName"].is_null() {
            a["skillName"] = snap
                .get(&canonical)
                .map_or_else(|| raw_id.clone().into(), |s| s.name.clone().into());
        }
        a["skillId"] = canonical.into();
    }
    Ok(Reply::ok(json!({ "assignments": assignments })))
}

/// `POST /api/skills/topics`: assign a skill (by any of its ids) to a topic.
pub(crate) async fn assign_topic(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let str_of = |k: &str| match b.get(k) {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(Failure::Validation("body".into())),
    };
    let (skill_id, topic) = (str_of("skillId")?, str_of("topic")?);
    let active = is_active(&b, false)?.unwrap_or(true);
    admin_or_reply!(principal);
    let user = principal.user.as_ref().map(|u| u.id.as_str());
    let snap = snapshot(&state).await?;
    let ws = reach(&principal, raw.as_deref());
    let Some(skill) = registry_get(&state, &snap, &skill_id, user, ws.as_deref()).await? else {
        return Ok(Reply::ok(json!({ "error": "Skill not found" })));
    };
    let skill_id = id_of(&skill).to_owned();
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM skill_topic_assignments WHERE skill_id = ANY($1) AND topic = $2 LIMIT 1",
    )
    .bind(snap.source_ids(&skill_id))
    .bind(&topic)
    .fetch_optional(state.db()?)
    .await?;
    if let Some(id) = existing {
        return Ok(Reply::ok(
            json!({ "error": "Assignment already exists", "existingId": id }),
        ));
    }
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO skill_topic_assignments AS t (skill_id, topic, is_active)
         VALUES ($1, $2, $3) RETURNING {TOPIC_JSON}"
    )))
    .bind(&skill_id)
    .bind(&topic)
    .bind(active)
    .fetch_one(state.db()?)
    .await?;
    Ok(Reply::ok(rows(&[text])?.remove(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_markdown_export_reads_back_what_needs_quoting() {
        for value in [
            "Plain text",
            "Plan: the week",
            "# not a comment",
            "a --- b ---- c",
            "\"quoted\" and\nsecond line",
            "123",
            "[list]",
        ] {
            let document = super::skill_markdown(&serde_json::json!({
                "name": value, "category": "general", "description": value, "content": "body",
            }));
            let read = crate::routes::skill_registry::parse_skill_md_keys(&document)
                .unwrap_or_else(|| panic!("{value:?} does not read back from {document}"))
                .0;
            assert_eq!(read.description, value.trim(), "{document}");
            assert_eq!(read.name, value.trim(), "{document}");
        }
    }

    #[test]
    fn portable_skill_drops_unset_members() {
        let row = json!({ "name": "N", "category": "c", "description": "d", "content": " \n",
            "principles": [], "bestPractices": ["b"], "antiPatterns": [], "frameworks": [] });
        assert_eq!(
            portable(&row),
            json!({ "name": "N", "category": "c", "description": "d", "bestPractices": ["b"] })
        );
        let row = json!({ "name": "N", "category": "c", "description": "d", "content": null,
            "principles": ["p"], "bestPractices": [], "antiPatterns": ["a"], "frameworks": ["f"] });
        assert_eq!(
            portable(&row),
            json!({ "name": "N", "category": "c", "description": "d",
                "principles": ["p"], "antiPatterns": ["a"], "frameworks": ["f"] })
        );
        let row = json!({ "name": "N", "category": "c", "description": "d", "content": "# x" });
        assert_eq!(portable(&row)["content"], "# x");
    }

    #[test]
    fn topic_bodies_follow_the_route_schemas() {
        let obj = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(is_active(&obj(json!({})), false).unwrap(), None);
        assert_eq!(
            is_active(&obj(json!({ "isActive": false, "x": 1 })), false).unwrap(),
            Some(false)
        );
        assert!(is_active(&obj(json!({ "isActive": "no" })), false).is_err());
        assert!(is_active(&obj(json!({})), true).is_err());
        assert!(is_active(&obj(json!({ "isActive": 1 })), true).is_err());
    }

    #[test]
    fn portable_content_uses_ecmascript_whitespace_without_rewriting_text() {
        let mut row = json!({"name": "N", "category": "c", "description": "d"});
        for content in [
            "",
            "\u{feff}\u{a0}\u{2028}\u{2029}\t\r\n",
            "\u{2000}\u{3000}",
        ] {
            row["content"] = json!(content);
            assert!(portable(&row).get("content").is_none(), "{content:?}");
        }
        for content in ["\u{85}", "\u{200b}", " \n# body\n "] {
            row["content"] = json!(content);
            assert_eq!(portable(&row)["content"], content);
        }
    }

    #[test]
    fn topic_toggle_rejects_null_and_non_boolean_values_in_both_schemas() {
        for value in [
            Value::Null,
            json!(0),
            json!(1),
            json!("true"),
            json!([]),
            json!({}),
        ] {
            let body = json!({"isActive": value}).as_object().cloned().unwrap();
            for required in [false, true] {
                assert!(
                    is_active(&body, required).is_err(),
                    "{body:?}, required={required}"
                );
            }
        }
        for active in [false, true] {
            let body = json!({"isActive": active, "extra": null})
                .as_object()
                .cloned()
                .unwrap();
            assert_eq!(is_active(&body, true).unwrap(), Some(active));
        }
    }
    #[test]
    fn skill_schema_rejects_each_invalid_text_and_array_field() {
        for create in [false, true] {
            for field in TEXT_FIELDS
                .into_iter()
                .chain(if create { Some("id") } else { None })
            {
                for invalid in [Value::Null, json!(false), json!(1), json!([]), json!({})] {
                    let mut body = json!({"name": "N", "description": "D"});
                    body[field] = invalid;
                    assert!(
                        skill_fields(body.as_object().unwrap(), create).is_err(),
                        "create={create}, field={field}: {body}"
                    );
                }
            }
            for field in ARRAY_FIELDS {
                for invalid in [
                    Value::Null,
                    json!(false),
                    json!(1),
                    json!("x"),
                    json!({}),
                    json!(["ok", null]),
                    json!(["ok", 1]),
                ] {
                    let mut body = json!({"name": "N", "description": "D"});
                    body[field] = invalid;
                    assert!(
                        skill_fields(body.as_object().unwrap(), create).is_err(),
                        "create={create}, field={field}: {body}"
                    );
                }
            }
        }
    }

    #[test]
    fn skill_schema_keeps_create_and_update_boundaries_distinct() {
        let obj = |v: Value| v.as_object().cloned().unwrap();
        for body in [json!({}), json!({"name": "N"}), json!({"description": "D"})] {
            assert!(skill_fields(&obj(body.clone()), true).is_err(), "{body}");
            assert!(skill_fields(&obj(body), false).is_ok());
        }
        // Zod's string schema accepts empty strings on create. Update's
        // non-blank requirement belongs to updateSkill, after authorization.
        for create in [false, true] {
            assert!(
                skill_fields(
                    &obj(json!({
                        "id": "", "name": "", "description": "", "category": "", "content": "",
                        "principles": [], "bestPractices": [""], "antiPatterns": ["x", "x"],
                        "frameworks": ["\\", "\n"], "ownerEditedAt": null, "isSystem": true
                    })),
                    create
                )
                .is_ok()
            );
        }
        assert!(skill_fields(&obj(json!({"id": null, "unknown": null})), false).is_ok());
        assert!(
            skill_fields(
                &obj(json!({"name": "N", "description": "D", "id": null})),
                true
            )
            .is_err()
        );
    }
}
