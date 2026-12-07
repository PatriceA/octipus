//! `/api/context-hooks` (src/api/routes/context-hooks.ts) over the hook store
//! (src/core/context-hooks/store.ts): the caller's own context hooks, the
//! built-ins as the caller left them. Personal: every query is bound to the
//! caller's user id.
//!
//! Native-safe (consistency audit): Node reads `context_hooks` from the
//! database at every agent start (`listContextHooks`), no cache. Node keeps
//! `GET /stats` (the memory panel asks the model registry for the
//! `background` and `embedding` topics) and `POST /eval`, `/eval/sweep`
//! (embedding search); see [`to_node`].

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::{body_object, rows, utf16_len};
use super::persona::json_body;
use crate::AppState;
use crate::host_schema::{self, Parsed};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

/// `BUILTIN_HOOKS`: key, name, description, kind, events.
const BUILTINS: [(&str, &str, &str, &str, &[&str]); 2] = [
    (
        "knowledge-recall",
        "Knowledge recall",
        "Searches your knowledge base and notes with each message and shows the agent the closest passages. Shows nothing when no passage is close enough.",
        "recall",
        &["turn_start", "worker_start"],
    ),
    (
        "notes-index",
        "Notes index",
        "Tells the agent which notes you have (pinned first, then recently changed), so it knows what to look up.",
        "notes_index",
        &["turn_start"],
    ),
];

const EVENTS: [&str; 2] = ["turn_start", "worker_start"];
const KINDS: [&str; 3] = ["recall", "note", "notes_index"];
const PURPOSES: [&str; 5] = [
    "note",
    "lesson",
    "document",
    "knowledge_artifact",
    "image_description",
];
const MAX_USER_HOOKS: usize = 20;

/// One row as Drizzle selects it (the members `fromRow` reads).
const ROW_JSON: &str = "json_build_object('id', id, 'builtin', builtin, 'name', name,
    'kind', kind, 'events', events, 'config', config, 'enabled', enabled)::text";

// ── hand-over ────────────────────────────────────────────────────────────

/// Requests whose body the route reads (`rest` follows `/api/context-hooks`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    (*method == Method::POST && rest.is_empty())
        || (*method == Method::PATCH && is_one_segment(rest))
}

fn is_one_segment(rest: &str) -> bool {
    rest.len() > 1 && !rest[1..].contains('/')
}

/// Node answers the stats and the recall eval, escaped paths, and bodies that
/// are not plain JSON.
pub(crate) fn to_node(method: &Method, rest: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    rest.contains('%')
        || rest.starts_with("/stats")
        || rest.starts_with("/eval")
        || (reads_body(method, rest) && json_body(headers, body).is_none())
}

// ── body ─────────────────────────────────────────────────────────────────

/// `hookBody` (the route's `TypeBox` schema), members that are not set are `None`.
#[derive(Default)]
struct HookBody {
    name: Option<String>,
    kind: Option<String>,
    events: Option<Vec<String>>,
    config: Option<Map<String, Value>>,
    enabled: Option<bool>,
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn short_string(v: &Value, max: usize) -> Result<String, Failure> {
    match v {
        Value::String(s) if utf16_len(s) <= max => Ok(s.clone()),
        _ => Err(invalid()),
    }
}

fn hook_body(bytes: &Bytes) -> Result<HookBody, Failure> {
    let b = body_object(bytes)?;
    let mut out = HookBody::default();
    if let Some(v) = b.get("name") {
        out.name = Some(short_string(v, 120)?);
    }
    if let Some(v) = b.get("kind") {
        out.kind = Some(short_string(v, 40)?);
    }
    if let Some(v) = b.get("events") {
        let Value::Array(items) = v else {
            return Err(invalid());
        };
        if items.len() > 4 {
            return Err(invalid());
        }
        out.events = Some(
            items
                .iter()
                .map(|e| short_string(e, 40))
                .collect::<Result<_, _>>()?,
        );
    }
    // ponytail: `TypeBox` drops the key schema of `t.Record` (`^.*$`), so a
    // config key longer than 60 passes in Node too; not checked here.
    if let Some(v) = b.get("config") {
        let Value::Object(m) = v else {
            return Err(invalid());
        };
        out.config = Some(m.clone());
    }
    if let Some(v) = b.get("enabled") {
        let Value::Bool(e) = v else {
            return Err(invalid());
        };
        out.enabled = Some(*e);
    }
    Ok(out)
}

// ── validation (`ContextHookError`) ──────────────────────────────────────

/// A `ContextHookError`: its status and message.
struct Refused(StatusCode, String);

impl Refused {
    fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    fn reply(self) -> Reply {
        Reply::status(self.0, json!({ "error": self.1 }))
    }
}

/// `validEvents`: deduplicated in first-seen order, all known.
fn valid_events(events: Option<&[String]>, fallback: &[String]) -> Result<Vec<String>, Refused> {
    let Some(events) = events else {
        return Ok(fallback.to_vec());
    };
    let mut seen: Vec<String> = vec![];
    for e in events {
        if !seen.contains(e) {
            seen.push(e.clone());
        }
    }
    if seen.iter().any(|e| !EVENTS.contains(&e.as_str())) {
        return Err(Refused::bad(format!(
            "events must be among {}",
            EVENTS.join(", ")
        )));
    }
    Ok(seen)
}

/// `KIND_CONFIG[kind].safeParse(config)` (Zod 4, unknown keys stripped):
/// the issues as `parseKindConfig` joins them, `None` when valid.
fn config_error(kind: &str, config: &Map<String, Value>) -> Option<String> {
    let int = |key: &str, min: f64, max: f64| -> Option<Parsed> {
        config
            .get(key)
            .map(|v| host_schema::int(Some(v), Some(min), Some(max)))
    };
    let num = |key: &str| -> Option<Parsed> {
        config.get(key).map(|v| host_schema::number(Some(v), 0, 1))
    };
    let fields: Vec<(&str, Option<Parsed>)> = match kind {
        "recall" => vec![
            ("limit", int("limit", 1.0, 10.0)),
            ("minSimilarity", num("minSimilarity")),
            ("keywordCoverage", num("keywordCoverage")),
            ("maxGap", num("maxGap")),
            ("tokenBudget", int("tokenBudget", 50.0, 4000.0)),
            ("excerptChars", int("excerptChars", 100.0, 3000.0)),
            (
                "purposes",
                config.get("purposes").map(|v| {
                    host_schema::array(
                        Some(v),
                        Some(1),
                        None,
                        |x| host_schema::enumeration(x, &PURPOSES),
                        host_schema::no_refine,
                    )
                }),
            ),
            (
                "includeProductDocs",
                config
                    .get("includeProductDocs")
                    .map(|v| host_schema::boolean(Some(v))),
            ),
        ],
        "note" => vec![
            (
                "slug",
                Some(host_schema::string(
                    config.get("slug"),
                    &[host_schema::S::Min(1), host_schema::S::Max(200)],
                )),
            ),
            ("tokenBudget", int("tokenBudget", 50.0, 4000.0)),
        ],
        _ => vec![
            ("limit", int("limit", 1.0, 50.0)),
            ("tokenBudget", int("tokenBudget", 30.0, 1000.0)),
        ],
    };
    let mut messages = vec![];
    for (key, parsed) in fields {
        let Some(Err(issues)) = parsed.map(Parsed::result) else {
            continue;
        };
        for d in host_schema::details(&issues)
            .as_array()
            .into_iter()
            .flatten()
        {
            let path = d["path"].as_str().unwrap_or_default();
            let path = if path.is_empty() {
                key.to_owned()
            } else {
                format!("{key}.{path}")
            };
            messages.push(format!(
                "{path}: {}",
                d["message"].as_str().unwrap_or_default()
            ));
        }
    }
    (!messages.is_empty()).then(|| messages.join("; "))
}

/// `validConfig`: what the user set (not the filled-in defaults), checked.
fn valid_config(kind: &str, config: Option<&Map<String, Value>>) -> Result<Value, Refused> {
    let config = config.cloned().unwrap_or_default();
    match config_error(kind, &config) {
        Some(e) => Err(Refused::bad(e)),
        None => Ok(Value::Object(config)),
    }
}

/// JavaScript `String.prototype.trim`.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// `requireName`: trimmed, at most 120 UTF-16 units.
fn require_name(name: Option<&str>) -> Result<String, Refused> {
    let trimmed = js_trim(name.unwrap_or_default());
    if trimmed.is_empty() {
        return Err(Refused::bad("A hook needs a name"));
    }
    let units: Vec<u16> = trimmed.encode_utf16().take(120).collect();
    Ok(String::from_utf16_lossy(&units))
}

// ── rows ─────────────────────────────────────────────────────────────────

/// `fromRow`: unknown events dropped, `config ?? {}`.
fn from_row(mut row: Value) -> Value {
    if let Some(events) = row.get_mut("events").and_then(Value::as_array_mut) {
        events.retain(|e| e.as_str().is_some_and(|e| EVENTS.contains(&e)));
    }
    if row.get("config").is_none_or(Value::is_null) {
        row["config"] = json!({});
    }
    row
}

/// `{ ...fromRow(row), id, kind }`: the id and kind of a built-in, in place.
fn as_builtin(row: Value, key: &str, kind: &str) -> Value {
    let mut row = from_row(row);
    row["id"] = Value::from(format!("builtin:{key}"));
    row["kind"] = Value::from(kind);
    row
}

async fn user_rows(db: &PgPool, user: &str) -> Result<Vec<Value>, Failure> {
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM context_hooks WHERE user_id = $1::uuid ORDER BY created_at ASC"
    )))
    .bind(user)
    .fetch_all(db)
    .await?;
    rows(&texts)
}

/// `listContextHooks`: built-ins first (as the user left them), then the
/// user's own hooks of a known kind.
async fn list_hooks(db: &PgPool, user: &str) -> Result<Vec<Value>, Failure> {
    let all = user_rows(db, user).await?;
    let mut out = vec![];
    for (key, name, _, kind, events) in BUILTINS {
        let changed = all
            .iter()
            .find(|r| r.get("builtin").and_then(Value::as_str) == Some(key));
        out.push(match changed {
            Some(row) => as_builtin(row.clone(), key, kind),
            None => json!({
                "builtin": key, "name": name, "kind": kind, "events": events,
                "config": {}, "enabled": true, "id": format!("builtin:{key}"),
            }),
        });
    }
    out.extend(
        all.into_iter()
            .filter(|r| {
                r.get("builtin").is_none_or(Value::is_null)
                    && r.get("kind")
                        .and_then(Value::as_str)
                        .is_some_and(|k| KINDS.contains(&k))
            })
            .map(from_row),
    );
    Ok(out)
}

fn user_id(p: &Principal) -> Option<&str> {
    p.user.as_ref().map(|u| u.id.as_str())
}

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_str().map(str::to_owned))
        .collect()
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `GET /api/context-hooks`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let settings = native.settings().current().await;
    // ponytail: the stored settings as `getConfig()` reads them; a stored
    // value the config schema would refuse is shown as stored, not defaulted.
    let setting = |key: &str, default: Value| {
        settings
            .as_ref()
            .and_then(|s| s.service.get(key).cloned())
            .unwrap_or(default)
    };
    let hooks: Vec<Value> = list_hooks(&native.db, user)
        .await?
        .into_iter()
        .map(|mut h| {
            let description = BUILTINS
                .iter()
                .find(|b| h["id"].as_str() == Some(&format!("builtin:{}", b.0)))
                .map_or(Value::Null, |b| Value::from(b.2));
            h["description"] = description;
            h
        })
        .collect();
    Ok(Reply::ok(json!({
        "enabled": setting("contextHooks.enabled", Value::Bool(true)),
        "maxTokens": setting("contextHooks.maxTokens", Value::from(2000)),
        "hooks": hooks,
    })))
}

/// `POST /api/context-hooks`: 201 with the new hook.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = hook_body(&bytes)?;
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    Ok(match create_hook(db, user, &body).await? {
        Ok(hook) => Reply::status(StatusCode::CREATED, hook),
        Err(refused) => refused.reply(),
    })
}

async fn create_hook(
    db: &PgPool,
    user: &str,
    body: &HookBody,
) -> Result<Result<Value, Refused>, Failure> {
    let kind = body.kind.as_deref().unwrap_or_default();
    if !KINDS.contains(&kind) {
        return Ok(Err(Refused::bad(format!(
            "kind must be one of {}",
            KINDS.join(", ")
        ))));
    }
    let events = match valid_events(body.events.as_deref(), &["turn_start".to_owned()]) {
        Ok(e) => e,
        Err(r) => return Ok(Err(r)),
    };
    let own: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM context_hooks WHERE user_id = $1::uuid AND builtin IS NULL",
    )
    .bind(user)
    .fetch_one(db)
    .await?;
    if usize::try_from(own).unwrap_or(usize::MAX) >= MAX_USER_HOOKS {
        return Ok(Err(Refused(
            StatusCode::CONFLICT,
            format!("At most {MAX_USER_HOOKS} hooks of your own"),
        )));
    }
    let name = match require_name(body.name.as_deref()) {
        Ok(n) => n,
        Err(r) => return Ok(Err(r)),
    };
    let config = match valid_config(kind, body.config.as_ref()) {
        Ok(c) => c,
        Err(r) => return Ok(Err(r)),
    };
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO context_hooks (user_id, builtin, name, kind, events, config, enabled)
         VALUES ($1::uuid, NULL, $2, $3, $4, $5::jsonb, $6) RETURNING {ROW_JSON}"
    )))
    .bind(user)
    .bind(&name)
    .bind(kind)
    .bind(&events)
    .bind(config.to_string())
    .bind(body.enabled.unwrap_or(true))
    .fetch_one(db)
    .await?;
    Ok(Ok(from_row(rows(&[text])?.pop().unwrap_or(Value::Null))))
}

/// `PATCH /api/context-hooks/{id}`: a built-in (`builtin:<key>`) or one of
/// the user's hooks.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = hook_body(&bytes)?;
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    let result = if let Some(key) = id.strip_prefix("builtin:") {
        update_builtin(db, user, key, &body).await?
    } else {
        update_own(db, user, &id, &body).await?
    };
    Ok(match result {
        Ok(hook) => Reply::ok(hook),
        Err(refused) => refused.reply(),
    })
}

async fn update_builtin(
    db: &PgPool,
    user: &str,
    key: &str,
    body: &HookBody,
) -> Result<Result<Value, Refused>, Failure> {
    let Some(&(_, _, _, kind, _)) = BUILTINS.iter().find(|b| b.0 == key) else {
        return Ok(Err(Refused(
            StatusCode::NOT_FOUND,
            "No such built-in hook".into(),
        )));
    };
    if body.kind.as_deref().is_some_and(|k| k != kind) {
        return Ok(Err(Refused::bad("A built-in hook keeps its kind")));
    }
    let current = list_hooks(db, user)
        .await?
        .into_iter()
        .find(|h| h["builtin"].as_str() == Some(key))
        .unwrap_or(Value::Null);
    // `body.name?.trim() || current.name`.
    let name = body
        .name
        .as_deref()
        .map(js_trim)
        .filter(|n| !n.is_empty())
        .map_or_else(
            || current["name"].as_str().unwrap_or_default().to_owned(),
            str::to_owned,
        );
    let events = match valid_events(body.events.as_deref(), &strings(&current["events"])) {
        Ok(e) => e,
        Err(r) => return Ok(Err(r)),
    };
    let config = match &body.config {
        Some(c) => match valid_config(kind, Some(c)) {
            Ok(c) => c,
            Err(r) => return Ok(Err(r)),
        },
        None => current["config"].clone(),
    };
    let enabled = body
        .enabled
        .unwrap_or_else(|| current["enabled"].as_bool().unwrap_or(true));
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO context_hooks (user_id, builtin, name, kind, events, config, enabled, updated_at)
         VALUES ($1::uuid, $2, $3, $4, $5, $6::jsonb, $7, now())
         ON CONFLICT (user_id, builtin) DO UPDATE SET name = EXCLUDED.name, kind = EXCLUDED.kind,
           events = EXCLUDED.events, config = EXCLUDED.config, enabled = EXCLUDED.enabled,
           updated_at = EXCLUDED.updated_at
         RETURNING {ROW_JSON}"
    )))
    .bind(user)
    .bind(key)
    .bind(&name)
    .bind(kind)
    .bind(&events)
    .bind(config.to_string())
    .bind(enabled)
    .fetch_one(db)
    .await?;
    let row = rows(&[text])?.pop().unwrap_or(Value::Null);
    Ok(Ok(as_builtin(row, key, kind)))
}

async fn update_own(
    db: &PgPool,
    user: &str,
    id: &str,
    body: &HookBody,
) -> Result<Result<Value, Refused>, Failure> {
    let missing = || Ok(Err(Refused(StatusCode::NOT_FOUND, "No such hook".into())));
    if !is_uuid(id) {
        return missing();
    }
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM context_hooks WHERE id = $1::uuid AND user_id = $2::uuid AND builtin IS NULL LIMIT 1",
    )
    .bind(id)
    .bind(user)
    .fetch_optional(db)
    .await?;
    let Some(kind) = kind else {
        return missing();
    };
    if body.kind.as_deref().is_some_and(|k| k != kind) {
        return Ok(Err(Refused::bad(
            "A hook keeps its kind; add a new one instead",
        )));
    }
    let name = match body
        .name
        .as_deref()
        .map(|n| require_name(Some(n)))
        .transpose()
    {
        Ok(n) => n,
        Err(r) => return Ok(Err(r)),
    };
    let events = match body
        .events
        .as_deref()
        .map(|e| valid_events(Some(e), &[]))
        .transpose()
    {
        Ok(e) => e,
        Err(r) => return Ok(Err(r)),
    };
    let config = match body
        .config
        .as_ref()
        .map(|c| valid_config(&kind, Some(c)))
        .transpose()
    {
        Ok(c) => c,
        Err(r) => return Ok(Err(r)),
    };
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE context_hooks SET name = coalesce($3, name), events = coalesce($4, events),
           config = coalesce($5::jsonb, config), enabled = coalesce($6, enabled), updated_at = now()
         WHERE id = $1::uuid AND user_id = $2::uuid RETURNING {ROW_JSON}"
    )))
    .bind(id)
    .bind(user)
    .bind(&name)
    .bind(&events)
    .bind(config.as_ref().map(Value::to_string))
    .bind(body.enabled)
    .fetch_optional(db)
    .await?;
    // ponytail: a row deleted between the select and the update makes Node
    // read `fromRow(undefined)` (500); Rust answers 500 as well.
    let Some(text) = text else {
        return Err(Failure::internal("context hook vanished during update"));
    };
    Ok(Ok(from_row(rows(&[text])?.pop().unwrap_or(Value::Null))))
}

/// `DELETE /api/context-hooks/{id}`: a user's hook, or a built-in back to its default.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    let deleted = if let Some(key) = id.strip_prefix("builtin:") {
        if BUILTINS.iter().any(|b| b.0 == key) {
            sqlx::query("DELETE FROM context_hooks WHERE user_id = $1::uuid AND builtin = $2")
                .bind(user)
                .bind(key)
                .execute(db)
                .await?;
            true
        } else {
            false
        }
    } else if is_uuid(&id) {
        sqlx::query("DELETE FROM context_hooks WHERE id = $1::uuid AND user_id = $2::uuid")
            .bind(&id)
            .bind(user)
            .execute(db)
            .await?
            .rows_affected()
            > 0
    } else {
        false
    };
    Ok(if deleted {
        Reply::ok(json!({ "ok": true }))
    } else {
        Reply::status(StatusCode::NOT_FOUND, json!({ "error": "No such hook" }))
    })
}

#[cfg(test)]
mod tests {
    use super::{config_error, valid_events};
    use serde_json::json;

    #[test]
    fn kind_config_messages_match_zod() {
        let cfg = |v: serde_json::Value| v.as_object().cloned().unwrap();
        assert_eq!(config_error("recall", &cfg(json!({}))), None);
        assert_eq!(
            config_error(
                "recall",
                &cfg(json!({ "limit": 11, "minSimilarity": "x", "purposes": ["nope"] }))
            )
            .as_deref(),
            Some(
                "limit: Too big: expected number to be <=10; minSimilarity: Invalid input: expected number, received string; purposes.0: Invalid option: expected one of \"note\"|\"lesson\"|\"document\"|\"knowledge_artifact\"|\"image_description\""
            )
        );
        assert_eq!(
            config_error("note", &cfg(json!({}))).as_deref(),
            Some("slug: Invalid input: expected string, received undefined")
        );
        assert_eq!(
            config_error("notes_index", &cfg(json!({ "limit": 1.5 }))).as_deref(),
            Some("limit: Invalid input: expected int, received number")
        );
    }

    #[test]
    fn events_are_deduplicated_and_checked() {
        let s = |v: &[&str]| v.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            valid_events(
                Some(&s(&["worker_start", "worker_start", "turn_start"])),
                &[]
            )
            .ok(),
            Some(s(&["worker_start", "turn_start"]))
        );
        assert!(valid_events(Some(&s(&["nope"])), &[]).is_err());
    }
}
