//! `/api/skills` (src/api/routes/skills.ts, skill-topic-assignments.ts): the
//! operations that read and write database rows only.
//!
//! Native: the plain JSON exports (`GET /skills/export`,
//! `GET /skills/{id}/export`; `toPortableSkill` in src/skills/markdown.ts)
//! and the topic-assignment writes (`PATCH /skills/topics/{id}`,
//! `PATCH /skills/topics/bulk/{skillId}`, `DELETE /skills/topics/{id}`).
//!
//! Node keeps everything that reads the skill registry's filesystem snapshot
//! (src/skills/registry.ts: list, one skill, usage, deletes, topic list and
//! create, `reload-mounted`; consistency audit §4, MOVE-WITH-3a), the
//! markdown exports, the exchange routes (bundle hashing, imports, registry
//! downloads), the skill create and edit (`isInPersonWrite` reads the login
//! session's user agent and the principal's kind, which the Rust principal
//! does not carry yet) and the proposal routes (learning service, model
//! calls). A bulk toggle of a mounted id (`external:…`) needs the snapshot's
//! source ids and goes to Node as well.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method};
use serde_json::{Map, Value, json};

use super::notes::{body_object, escapes_ok, rows};
use super::notifications::query_map;
use super::persona::json_body;
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply, guards, js_trim};

/// `skill_topic_assignments` row as Drizzle's `.returning()` gives it.
const TOPIC_JSON: &str = "json_build_object('id', t.id, 'skillId', t.skill_id, 'topic', t.topic,
    'isActive', t.is_active,
    'createdAt', to_char(t.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
    'updatedAt', to_char(t.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text";

/// The skill members `toPortableSkill` reads.
const SKILL_JSON: &str = "json_build_object('name', s.name, 'category', s.category,
    'description', s.description, 'content', s.content, 'principles', s.principles,
    'bestPractices', s.best_practices, 'antiPatterns', s.anti_patterns,
    'frameworks', s.frameworks)::text";

/// `visibleTo($1)`: system, own and the user's orgs' skills.
const VISIBLE: &str = "(s.is_system OR s.user_id = $1::uuid
    OR s.org_id IN (SELECT m.org_id FROM org_members m WHERE m.user_id = $1::uuid))";

/// Bodies the native handlers parse (the topic toggles).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    method == Method::PATCH && rest.starts_with("/topics/")
}

/// Whether Node answers this request (see the module comment); decided
/// before the pipeline. Escaped paths, query strings Node could read
/// differently (bad escapes, repeated keys) and bodies that are not plain
/// JSON go to Node as well.
pub(crate) fn to_node(
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    // `/exchange/export` is a literal route Node matches before `/:id/export`.
    if rest.contains('%') || rest == "/exchange/export" {
        return true;
    }
    if *method == Method::GET {
        let Some(q) = query else { return false };
        if !escapes_ok(q) {
            return true;
        }
        let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(q).unwrap_or_default();
        let mut seen = HashSet::new();
        return pairs
            .iter()
            .any(|(k, v)| !seen.insert(k.as_str()) || (k == "format" && v == "markdown"));
    }
    if rest
        .strip_prefix("/topics/bulk/")
        .is_some_and(|id| id.starts_with("external:"))
    {
        return true;
    }
    reads_body(method, rest) && json_body(headers, body).is_none()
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

/// `GET /api/skills/export?ids&format` (JSON; markdown is Node's).
pub(crate) async fn export(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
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
    let skills: Vec<Value> = rows.iter().map(portable).collect();
    Ok(Reply::ok(json!({ "skills": skills })))
}

/// `GET /api/skills/{id}/export?format` (JSON; markdown is Node's).
pub(crate) async fn export_one(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let rows = by_ids(&state, &principal, &[id]).await?;
    Ok(match rows.first() {
        Some(row) => Reply::ok(portable(row)),
        None => Reply::status(
            axum::http::StatusCode::NOT_FOUND,
            json!({ "error": "Skill not found" }),
        ),
    })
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

/// `PATCH /api/skills/topics/{id}`.
pub(crate) async fn topic_update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let active = is_active(&b, false)?;
    admin_or_reply!(principal);
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE skill_topic_assignments AS t
            SET is_active = COALESCE($2, t.is_active),
                updated_at = date_trunc('milliseconds', clock_timestamp())
          WHERE t.id = $1::uuid RETURNING {TOPIC_JSON}"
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

/// `PATCH /api/skills/topics/bulk/{skillId}` (a database skill's id: its
/// only source id).
pub(crate) async fn topic_bulk(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(skill_id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(active) = is_active(&b, true)? else {
        return Err(Failure::Validation("body".into()));
    };
    admin_or_reply!(principal);
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE skill_topic_assignments AS t
            SET is_active = $2, updated_at = date_trunc('milliseconds', clock_timestamp())
          WHERE t.skill_id = $1 RETURNING {TOPIC_JSON}"
    )))
    .bind(&skill_id)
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
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    admin_or_reply!(principal);
    let deleted: Option<i32> =
        sqlx::query_scalar("DELETE FROM skill_topic_assignments WHERE id = $1::uuid RETURNING 1")
            .bind(&id)
            .fetch_optional(state.db()?)
            .await?;
    Ok(Reply::ok(json!({ "deleted": deleted.is_some() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        h
    }

    #[test]
    fn hands_markdown_repeated_keys_escapes_and_mounted_bulk_to_node() {
        let h = json_headers();
        let get = |rest: &str, q: Option<&str>| to_node(&Method::GET, rest, q, &h, b"");
        assert!(!get("/export", None));
        assert!(get("/exchange/export", None));
        assert!(get("/exchange/export", Some("ids=a")));
        assert!(!get("/export", Some("format=json&ids=a,b")));
        assert!(get("/export", Some("format=markdown")));
        assert!(get("/x/export", Some("format=markdown")));
        assert!(get("/export", Some("ids=a&ids=b")));
        assert!(get("/export", Some("ids=%zz")));
        assert!(get("/a%20b/export", None));
        let patch = |rest: &str, body: &[u8]| to_node(&Method::PATCH, rest, None, &h, body);
        assert!(!patch("/topics/x", b"{}"));
        assert!(patch("/topics/x", b"not json"));
        assert!(!patch("/topics/bulk/conf-skill", br#"{"isActive":true}"#));
        assert!(patch("/topics/bulk/external:a:b", br#"{"isActive":true}"#));
        assert!(to_node(
            &Method::PATCH,
            "/topics/x",
            None,
            &HeaderMap::new(),
            b"{}"
        ));
        assert!(!to_node(
            &Method::DELETE,
            "/topics/x",
            None,
            &HeaderMap::new(),
            b""
        ));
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
    fn export_query_handover_decodes_keys_and_values_before_matching() {
        let headers = json_headers();
        for query in [
            "format=mark%64own",
            "for%6Dat=markdown",
            "ids=a&%69ds=b",
            "x=one&x=two",
            "ids=%",
            "ids=%0",
        ] {
            assert!(
                to_node(&Method::GET, "/export", Some(query), &headers, b""),
                "{query}"
            );
        }
        for query in [
            "",
            "ids=",
            "ids=a%2Cb",
            "format=Markdown",
            "format=json&ids=a",
        ] {
            assert!(
                !to_node(&Method::GET, "/export", Some(query), &headers, b""),
                "{query}"
            );
        }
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
}
