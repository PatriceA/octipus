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

/// Skill rows by `WHERE {cond}`; the user id (if any) binds first, then the
/// id list (if any).
async fn skill_rows(
    state: &AppState,
    cond: &str,
    order: bool,
    user: Option<&str>,
    ids: Option<&[String]>,
) -> Result<Vec<Value>, Failure> {
    let order = if order { " ORDER BY s.id" } else { "" };
    let sql = format!("SELECT {SKILL_JSON} FROM skills s WHERE {cond}{order}");
    let mut q = sqlx::query_scalar(sqlx::AssertSqlSafe(sql));
    if let Some(u) = user {
        q = q.bind(u);
    }
    if let Some(ids) = ids {
        q = q.bind(ids);
    }
    let texts: Vec<String> = q.fetch_all(state.db()?).await?;
    rows(&texts)
}

/// `findByIds` (admin) / `findVisibleByIds` (user), ordered by id;
/// anonymous: the system skills among them, unordered.
async fn by_ids(
    state: &AppState,
    principal: &Principal,
    ids: &[String],
) -> Result<Vec<Value>, Failure> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    match &principal.user {
        Some(_) if principal.is_admin() => {
            skill_rows(state, "s.id = ANY($1)", true, None, Some(ids)).await
        }
        Some(u) => {
            let cond = format!("s.id = ANY($2) AND {VISIBLE}");
            skill_rows(state, &cond, true, Some(&u.id), Some(ids)).await
        }
        None => {
            skill_rows(
                state,
                "s.id = ANY($1) AND s.is_system",
                false,
                None,
                Some(ids),
            )
            .await
        }
    }
}

/// `GET /api/skills/export?ids&format`.
pub(crate) async fn export(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Response, Failure> {
    let q = query_map(raw.as_deref());
    let rows = match q.get("ids").filter(|v| !v.is_empty()) {
        Some(ids) => {
            let list: Vec<String> = ids
                .split(',')
                .map(|s| js_trim(s).to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            by_ids(&state, &principal, &list).await?
        }
        // Every custom skill of the user (the system principal: every
        // non-system one), anonymous: system skills; unordered like Node.
        None => match &principal.user {
            Some(u) if u.id == "system" => {
                skill_rows(&state, "NOT s.is_system", false, None, None).await?
            }
            Some(u) => skill_rows(&state, "s.user_id = $1::uuid", false, Some(&u.id), None).await?,
            None => skill_rows(&state, "s.is_system", false, None, None).await?,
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
    let rows = by_ids(&state, &principal, &[id]).await?;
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
    'isSystem', s.is_system, 'userId', s.user_id, 'orgId', s.org_id, 'triggers', s.triggers,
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
/// system user or none), then the mounted ones, minus the owner's removals.
pub(crate) async fn all_skills(
    state: &AppState,
    snap: &Snapshot,
    owner: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    let texts: Vec<String> = match owner.filter(|u| *u != "system") {
        Some(u) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {VIEW_JSON} FROM skills s WHERE {VISIBLE}"
            )))
            .bind(u)
            .fetch_all(state.db()?)
            .await?
        }
        None => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {VIEW_JSON} FROM skills s"
            )))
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
/// `findVisibleByIds`), then the mounted ones in the order asked.
pub(crate) async fn get_by_ids(
    state: &AppState,
    snap: &Snapshot,
    ids: &[&str],
    user: Option<&str>,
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
                "SELECT {VIEW_JSON} FROM skills s WHERE s.id = ANY($2) AND {VISIBLE} ORDER BY s.id"
            )))
            .bind(u)
            .bind(&db_ids)
            .fetch_all(state.db()?)
            .await?,
            None => {
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT {VIEW_JSON} FROM skills s WHERE s.id = ANY($1) ORDER BY s.id"
                )))
                .bind(&db_ids)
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

/// `registry.get(id, user)`.
pub(crate) async fn registry_get(
    state: &AppState,
    snap: &Snapshot,
    id: &str,
    user: Option<&str>,
) -> Result<Option<Value>, Failure> {
    let id = snap.canonical_id(id);
    if user.is_some() {
        return Ok(get_by_ids(state, snap, &[id], user)
            .await?
            .into_iter()
            .next());
    }
    if is_external(id) {
        return Ok(snap.get(id).map(|s| snap.json(s)));
    }
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {VIEW_JSON} FROM skills s WHERE s.id = $1 LIMIT 1"
    )))
    .bind(id)
    .fetch_optional(state.db()?)
    .await?;
    Ok(text
        .map(|t| view_rows(&[t]))
        .transpose()?
        .and_then(|mut r| r.pop()))
}

fn status(code: StatusCode, error: &str) -> Reply {
    Reply::status(code, json!({ "error": error }))
}

fn not_authenticated() -> Reply {
    status(StatusCode::UNAUTHORIZED, "Not authenticated")
}

/// `GET /api/skills`: what the user sees, with the Skills page's flags.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let snap = snapshot(&state).await?;
    let user = principal.user.as_ref();
    let owner = user.map(|u| u.id.as_str());
    let found = all_skills(&state, &snap, owner).await?;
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
) -> Result<Reply, Failure> {
    let snap = snapshot(&state).await?;
    let user = principal.user.as_ref().map(|u| u.id.as_str());
    let skill = registry_get(&state, &snap, &id, user)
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

/// The owner of a personal chat the principal reaches by id
/// (`scopedRepos(principal).sessions.findById`); a space principal has no
/// personal door (Node throws).
async fn session_owner(
    state: &AppState,
    principal: &Principal,
    id: &str,
) -> Result<Option<String>, Failure> {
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
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT s.user_id::text FROM sessions s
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

/// `getSkillModes`: user defaults, then the session's choices over them,
/// keyed by canonical id in first-seen order.
pub(crate) async fn skill_modes(
    state: &AppState,
    snap: &Snapshot,
    owner: &str,
    session: Option<&str>,
) -> Result<Vec<(String, String)>, Failure> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT skill_id, scope, mode FROM skill_selections
          WHERE user_id = $1 AND scope = ANY($2)",
    )
    .bind(owner)
    .bind(match session {
        Some(s) => vec![String::new(), s.to_owned()],
        None => vec![String::new()],
    })
    .fetch_all(state.db()?)
    .await?;
    let mut modes: Vec<(String, String)> = vec![];
    for default in [true, false] {
        for (skill, scope, mode) in &rows {
            if scope.is_empty() != default {
                continue;
            }
            let id = snap.canonical_id(skill);
            match modes.iter_mut().find(|(k, _)| k == id) {
                Some(entry) => entry.1.clone_from(mode),
                None => modes.push((id.to_owned(), mode.clone())),
            }
        }
    }
    Ok(modes)
}

/// `GET /api/skills/usage?sessionId`.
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
    if let Some(id) = session {
        match session_owner(&state, &principal, id).await? {
            Some(o) => owner = o,
            None => return Ok(status(StatusCode::NOT_FOUND, "Session not found")),
        }
    }
    let snap = snapshot(&state).await?;
    let modes = skill_modes(&state, &snap, &owner, session).await?;
    let available = all_skills(&state, &snap, Some(&owner)).await?;
    let mode_of = |id: &str| {
        modes
            .iter()
            .find(|(k, _)| k == id)
            .map_or("automatic", |(_, m)| m.as_str())
            .to_owned()
    };
    let mut skills: Vec<Value> = available
        .iter()
        .map(|s| {
            json!({ "id": s["id"], "name": s["name"], "description": s["description"],
                "mode": mode_of(id_of(s)), "available": true })
        })
        .collect();
    // Deleted or unmounted pins remain removable rather than silently disappearing.
    for (id, mode) in &modes {
        if !available.iter().any(|s| id_of(s) == id) {
            skills.push(json!({ "id": id, "name": id,
                "description": "This selected skill is unavailable. Choose Automatic to continue without it.",
                "mode": mode, "available": false }));
        }
    }
    Ok(Reply::ok(json!({ "skills": skills })))
}

/// The `PATCH /api/skills/usage` body schema.
fn usage_body(b: &Map<String, Value>) -> Result<(String, String, Option<String>), Failure> {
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
    let session = match b.get("sessionId") {
        None => None,
        Some(Value::String(s)) if is_uuid(s) => Some(s.clone()),
        Some(_) => return Err(invalid()),
    };
    Ok((skill, mode, session))
}

/// `PATCH /api/skills/usage`: the user's mode for a skill, as a default or
/// for one of their chats (`skillSelectionRepository.set`).
pub(crate) async fn set_usage(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let (skill_id, mode, session) = usage_body(&body_object(&bytes)?)?;
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let owner = user.id.clone();
    if let Some(id) = &session {
        let Some(chat_owner) = session_owner(&state, &principal, id).await? else {
            return Ok(status(StatusCode::NOT_FOUND, "Session not found"));
        };
        // Admins may read another user's chat, but never change that user's skill defaults.
        if chat_owner != owner {
            return Ok(status(
                StatusCode::FORBIDDEN,
                "Only the chat owner can change its skills",
            ));
        }
    }
    if mode == "session" && session.is_none() {
        return Ok(status(StatusCode::BAD_REQUEST, "A session is required"));
    }
    let snap = snapshot(&state).await?;
    let skill_id = snap.canonical_id(&skill_id).to_owned();
    if mode != "automatic"
        && !all_skills(&state, &snap, Some(&owner))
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
        session.as_deref(),
        &aliases,
    )
    .await?;
    Ok(Reply::ok(json!({ "saved": true })))
}

/// `HELP` of src/skills/selection-command.ts.
const SELECTION_HELP: &str = "Skills: /skills [list] | /skills <id or name> always|session|auto | /skills <id or name> auto --global\nAlways is your default for all chats. Session and auto override it only in this chat. Changes apply to new turns and agents.";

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
    let global = args.ends_with(" --global");
    let input = if global {
        crate::pipeline::js_trim(&args[..args.len() - 9])
    } else {
        args
    };
    let pick = PICK
        .as_ref()
        .ok_or_else(|| Failure::internal("skill pick pattern"))?
        .captures(input);
    if !input.is_empty() && input != "list" && pick.is_none() {
        return Ok(SELECTION_HELP.into());
    }
    // Never allow a command to write another user's session, even with a guessed id.
    if let Some(id) = session {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT user_id::text, kind FROM sessions WHERE id = $1::uuid")
                .bind(id)
                .fetch_optional(state.db()?)
                .await?;
        if !row.is_some_and(|(owner, kind)| owner == user && kind != "room") {
            return Ok("Session not found. Start or select a chat first.".into());
        }
    }
    let snap = snapshot(state).await?;
    let available = all_skills(state, &snap, Some(user)).await?;
    let modes = skill_modes(state, &snap, user, if global { None } else { session }).await?;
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
    if mode == "session" && (global || session.is_none()) {
        return Ok("This session requires an active chat and cannot use --global.".into());
    }
    let canonical = snap.canonical_id(name);
    let mut found: Vec<&Value> = available.iter().filter(|s| id_of(s) == canonical).collect();
    if found.is_empty() {
        let lower = name.to_lowercase();
        found = available
            .iter()
            .filter(|s| s["name"].as_str().unwrap_or_default().to_lowercase() == lower)
            .collect();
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
    let session_scope = if global { None } else { session };
    write_selection(
        state.db()?,
        user,
        &skill_id,
        mode,
        session_scope,
        &snap.source_ids(&skill_id),
    )
    .await?;
    let label = match mode {
        "always" => "Always (all your chats)",
        "session" => "This session",
        _ if session_scope.is_none() => "Automatic (default)",
        _ => "Automatic (this session)",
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
async fn write_selection(
    db: &sqlx::PgPool,
    owner: &str,
    skill_id: &str,
    mode: &str,
    session: Option<&str>,
    aliases: &[String],
) -> Result<(), sqlx::Error> {
    let scope = if mode == "always" {
        String::new()
    } else {
        session.unwrap_or_default().to_owned()
    };
    let old: Vec<&String> = aliases.iter().filter(|id| *id != skill_id).collect();
    let mut tx = db.begin().await?;
    if !old.is_empty() {
        sqlx::query(
            "DELETE FROM skill_selections WHERE user_id = $1 AND skill_id = ANY($2) AND scope = $3",
        )
        .bind(owner)
        .bind(&old)
        .bind(&scope)
        .execute(&mut *tx)
        .await?;
    }
    if mode == "automatic" && session.is_none() {
        sqlx::query(
            "DELETE FROM skill_selections WHERE user_id = $1 AND skill_id = $2 AND scope = $3",
        )
        .bind(owner)
        .bind(skill_id)
        .bind(&scope)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO skill_selections (user_id, skill_id, scope, mode) VALUES ($1, $2, $3, $4)
             ON CONFLICT (user_id, scope, skill_id) DO UPDATE SET mode = $4",
        )
        .bind(owner)
        .bind(skill_id)
        .bind(&scope)
        .bind(mode)
        .execute(&mut *tx)
        .await?;
    }
    // Choosing Always also clears this session's override.
    if let (true, Some(id)) = (mode == "always", session) {
        sqlx::query(
            "DELETE FROM skill_selections WHERE user_id = $1 AND skill_id = ANY($2) AND scope = $3",
        )
        .bind(owner)
        .bind(aliases)
        .bind(id)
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

/// `POST /api/skills`: a custom skill of the user; created in person it is
/// locked against learning patches (`ownerEditedAt`).
pub(crate) async fn create_skill(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    skill_fields(&b, true)?;
    let Some(user) = principal.user.as_ref() else {
        // Node answers 200 here.
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let empty = || "[]".to_owned();
    let row: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO skills AS s (id, name, category, description, content, principles,
            best_practices, anti_patterns, frameworks, is_system, user_id, owner_edited_at)
         VALUES (COALESCE($1, gen_random_uuid()::text), $2, $3, $4, $5, $6::jsonb, $7::jsonb,
            $8::jsonb, $9::jsonb, false, $10::uuid, CASE WHEN $11 THEN now() END)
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
    .fetch_one(state.db()?)
    .await?;
    Ok(Reply::ok(rows(&[row])?.remove(0)))
}

/// `PATCH /api/skills/{id}`: `updateSkill` (src/skills/update.ts). A name or
/// description change drops the embedding for the backfill; the owner editing
/// in person stamps `ownerEditedAt`.
pub(crate) async fn update_skill(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    skill_fields(&b, false)?;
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
    let existing: Option<(Option<String>, bool, String, String)> = sqlx::query_as(
        "SELECT user_id::text, is_system, name, description FROM skills WHERE id = $1 LIMIT 1",
    )
    .bind(&id)
    .fetch_optional(state.db()?)
    .await?;
    let Some((row_owner, is_system, name, description)) = existing else {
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
    if !TEXT_FIELDS
        .iter()
        .chain(&ARRAY_FIELDS)
        .any(|k| b.contains_key(*k))
    {
        return Ok(status(
            StatusCode::BAD_REQUEST,
            "Provide at least one skill field to update",
        ));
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
    .bind(principal.is_in_person_write() && own)
    .bind(reembed)
    .fetch_optional(state.db()?)
    .await?;
    let Some(row) = row else {
        return Ok(status(StatusCode::NOT_FOUND, "Skill not found"));
    };
    Ok(Reply::ok(rows(&[row])?.remove(0)))
}

/// `DELETE /api/skills/{id}`: a shared, system or mounted skill is removed
/// for the user only (`hiddenSkillRepository.hide`); an own one is deleted.
pub(crate) async fn delete_skill(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    DecodedParam(id): DecodedParam,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let owner = user.id.as_str();
    let snap = snapshot(&state).await?;
    let Some(existing) = registry_get(&state, &snap, &id, Some(owner)).await? else {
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
    sqlx::query("DELETE FROM skill_selections WHERE skill_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let deleted = sqlx::query("DELETE FROM skills WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(Reply::ok(
        json!({ "deleted": deleted > 0, "removal": "deleted" }),
    ))
}

/// `GET /api/skills/topics?topic&skillId`: every assignment (an empty filter
/// is none), for a non-admin only those of skills they see.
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
    if !principal.is_admin() {
        // Another user's private skill stays invisible, name included.
        let visible: HashSet<String> = all_skills(&state, &snap, Some(&user.id))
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
    let Some(skill) = registry_get(&state, &snap, &skill_id, user).await? else {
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
