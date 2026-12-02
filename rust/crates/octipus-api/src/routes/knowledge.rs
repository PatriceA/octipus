//! `/api/knowledge` (src/api/routes/knowledge.ts): the read operations.
//!
//! Native: the list (`listAll`), one entry (`readById`) and the cleanup
//! history (`getCleanupHistory`) in the personal and the audited install
//! scope (src/core/rag/knowledge-scope.ts, src/core/rag/embeddings.ts), the
//! stats (`getStats`, DB only) whatever the embedding capability, and the
//! answers of readiness and search while no embedding model is configured
//! (the capability gate, src/core/capabilities/gates.ts).
//!
//! Node keeps: every request acting in a space (space scope, guest folders),
//! readiness and search once an embedding model is bound (the KB self-check,
//! its cached verdict and the vector search need an embedding client and the
//! provider router, neither ported yet; search also needs the repo graph),
//! and the writes (`DELETE /{id}`, `/cleanup`, `/index`: consistency audit,
//! MOVE-WITH-4c).

use std::collections::HashSet;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode};
use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::{body_object, escapes_ok, rows};
use super::notifications::{js_parse_int, query_map};
use super::persona::json_body;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

/// `capabilityOffText('embedding')` (src/shared/capabilities.ts).
const EMBEDDING_OFF: &str = "Search & memory is not configured on this install: it needs an embedding model. An admin sets it up on the Topics page.";

/// `ISO` timestamp as `Date.toISOString` writes it.
macro_rules! iso {
    ($col:literal) => {
        concat!(
            "to_char(",
            $col,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')"
        )
    };
}

/// `scopePredicate(scope, 'read', 'e')`: `$1` user id, `$2` workspace id,
/// `$3` install (every row). Personal: own rows of the request's workspace
/// or user-level ones, never a space's; product docs for everyone.
const VISIBLE: &str = "($3 OR (e.user_id = $1::uuid
      AND ($2::uuid IS NULL OR e.workspace_id = $2::uuid OR e.workspace_id IS NULL)
      AND (e.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = e.workspace_id AND pw.kind = 'personal')))
    OR (e.user_id IS NULL AND e.metadata->>'source' = 'octipus-docs'))";

/// `notArchivedNoteSql`: an archived note's chunks are out of the listing.
const NOT_ARCHIVED: &str = "NOT EXISTS (SELECT 1 FROM notes archived_note
    WHERE archived_note.archived_at IS NOT NULL AND 'note:' || archived_note.id::text = e.source_id)";

/// The bodies the native handlers parse.
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    method == Method::POST && rest == "/search"
}

/// A request acting in a space: the space scope (and a guest's folders) is
/// Node's.
pub(crate) fn node_scope(path: &str, principal: &Principal) -> bool {
    path.strip_prefix("/api/knowledge")
        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        && matches!(principal.workspace, Some(Workspace::Shared { .. }))
}

/// Whether Node answers this request (see the module comment); decided
/// before the pipeline.
pub(crate) async fn to_node(
    db: &PgPool,
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if shape_to_node(method, rest, query, headers, body) {
        return true;
    }
    let gated = matches!(
        (method, rest),
        (&Method::GET, "/readiness") | (&Method::POST, "/search")
    );
    // Unknown capability state: Node decides.
    gated && embedding_on(db).await.unwrap_or(true)
}

/// The request-shape half of [`to_node`]: escaped paths, query strings Node
/// could read differently (bad escapes, repeated keys), a `limit`/`offset`
/// that is not plain digits (`parseInt` of anything else reaches the
/// database as `NaN`, a negative or a fraction), a decoded NUL (the database
/// rejects it in text, and Node's error body is its own) and a search body
/// that is not JSON.
fn shape_to_node(
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if rest.contains('%') {
        return true;
    }
    if let Some(q) = query {
        if !escapes_ok(q) {
            return true;
        }
        let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(q).unwrap_or_default();
        let mut seen = HashSet::new();
        let odd_number = |k: &str, v: &str| {
            (k == "limit" || k == "offset")
                && !v.is_empty()
                && !(v.len() <= 15 && v.bytes().all(|c| c.is_ascii_digit()))
        };
        if pairs.iter().any(|(k, v)| {
            !seen.insert(k.as_str()) || odd_number(k, v) || v.contains('\0') || k.contains('\0')
        }) {
            return true;
        }
    }
    reads_body(method, rest) && json_body(headers, body).is_none()
}

/// The `embedding` capability resolver: an enabled install model explicitly
/// bound to the `embedding` topic (`getModelForTopic` + `explicitlyBound`).
pub(crate) async fn embedding_on(db: &PgPool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM model_config WHERE is_enabled AND owner_user_id IS NULL
           AND (topic_roles->>'embedding' = 'primary' OR 'embedding' = ANY(topics)))",
    )
    .fetch_one(db)
    .await
}

/// `capabilityRefused(set, 'embedding')`.
fn embedding_refused() -> Reply {
    Reply::status(
        StatusCode::CONFLICT,
        json!({
            "error": EMBEDDING_OFF,
            "code": "capability_not_configured",
            "capability": "embedding",
            "setupHref": "/topics",
        }),
    )
}

/// `scopeQuery`: absent, `personal` or `install`.
fn scope_param(q: &std::collections::HashMap<String, String>) -> Result<bool, Failure> {
    match q.get("scope").map(String::as_str) {
        None | Some("personal") => Ok(false),
        Some("install") => Ok(true),
        Some(_) => Err(Failure::Validation("query".into())),
    }
}

/// A resolved knowledge scope: `(user id, workspace id, install)`.
type Scope = (String, Option<String>, bool);

/// `requestScope` for a read: the personal scope, or the install scope for
/// an admin (audited). `Err` is the route's refusal.
async fn request_scope(
    db: &PgPool,
    p: &Principal,
    install: bool,
    op: &str,
    details: Map<String, Value>,
) -> Result<Result<Scope, Reply>, Failure> {
    let Some(user) = &p.user else {
        return Ok(Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        )));
    };
    if !install {
        // `principalKnowledgeScope` → `requireUserId`: the knowledge base is per user.
        if !is_uuid(&user.id) {
            return Err(Failure::internal(format!(
                "Knowledge access needs a signed-in user (got \"{}\")",
                user.id
            )));
        }
        let ws = match &p.workspace {
            Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.clone()),
            None => None,
        };
        return Ok(Ok((user.id.clone(), ws, false)));
    }
    if !user.is_admin {
        return Ok(Err(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Install scope requires an admin" }),
        )));
    }
    let resource = details.get("id").and_then(Value::as_str).map(str::to_owned);
    let mut all = Map::new();
    all.insert("op".into(), Value::String(op.into()));
    all.extend(details);
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, 'knowledge_install_access', 'knowledge', $2, $3::jsonb)",
    )
    .bind(&user.id)
    .bind(resource)
    .bind(Value::Object(all).to_string())
    .execute(db)
    .await?;
    Ok(Ok((user.id.clone(), None, true)))
}

macro_rules! scope_or_reply {
    ($e:expr) => {
        match $e? {
            Ok(s) => s,
            Err(reply) => return Ok(reply),
        }
    };
}

/// `query.x ? parseInt(query.x, 10) : fallback` for the plain digits
/// [`shape_to_node`] lets through.
fn int_param(q: &std::collections::HashMap<String, String>, key: &str, fallback: i64) -> i64 {
    #[allow(clippy::cast_possible_truncation)] // at most 15 digits
    q.get(key)
        .filter(|v| !v.is_empty())
        .and_then(|v| js_parse_int(v))
        .map_or(fallback, |n| n as i64)
}

/// `metadata || {}`.
fn metadata_or_empty(mut row: Value) -> Value {
    if let Some(m) = row.get_mut("metadata") {
        let falsy = match m {
            Value::Null => true,
            Value::Bool(b) => !*b,
            Value::Number(n) => n.as_f64().is_none_or(|f| f == 0.0),
            Value::String(s) => s.is_empty(),
            _ => false,
        };
        if falsy {
            *m = json!({});
        }
    }
    row
}

/// `GET /api/knowledge/readiness` while no embedding model is configured.
pub(crate) async fn readiness() -> Reply {
    Reply::ok(json!({
        "ready": false,
        "configured": false,
        "reason": EMBEDDING_OFF,
        "lastCheckedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    }))
}

/// `GET /api/knowledge/stats?scope`: the route schema, the capability gate,
/// the scope, then `getStats` (grouped by purpose, models, content length,
/// age and abstract coverage; no archived-note filter, like Node).
pub(crate) async fn stats(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let install = scope_param(&query_map(raw.as_deref()))?;
    let db = state.db()?;
    if !embedding_on(db).await? {
        return Ok(embedding_refused());
    }
    let (user, ws, all) =
        scope_or_reply!(request_scope(db, &principal, install, "stats", Map::new()).await);
    // Node's counts in one statement; `min/max(created_at)::text` is the
    // session's text form, as Node's `pg` reads it.
    let text: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH v AS (SELECT e.* FROM embeddings e WHERE {VISIBLE})
         SELECT json_build_object(
           'total', (SELECT count(*)::int FROM v),
           'byPurpose', (SELECT coalesce(json_object_agg(purpose, n), '{{}}')
                           FROM (SELECT purpose, count(*)::int AS n FROM v GROUP BY purpose) p),
           'avgContentLength', (SELECT coalesce(avg(length(content)), 0)::int FROM v),
           'oldestEntry', (SELECT min(created_at)::text FROM v),
           'newestEntry', (SELECT max(created_at)::text FROM v),
           'ageDistribution', (SELECT json_build_object(
              'last24h', count(*) FILTER (WHERE created_at >= now() - interval '24 hours')::int,
              'last7d', count(*) FILTER (WHERE created_at >= now() - interval '7 days' AND created_at < now() - interval '24 hours')::int,
              'last30d', count(*) FILTER (WHERE created_at >= now() - interval '30 days' AND created_at < now() - interval '7 days')::int,
              'older', count(*) FILTER (WHERE created_at < now() - interval '30 days')::int) FROM v),
           'abstractCoverage', (SELECT json_build_object(
              'withAbstract', count(*) FILTER (WHERE abstract IS NOT NULL)::int,
              'withoutAbstract', count(*) FILTER (WHERE abstract IS NULL)::int) FROM v)
         )::text"
    )))
    .bind(&user)
    .bind(&ws)
    .bind(all)
    .fetch_one(db)
    .await?;
    // Node's own statement: `DISTINCT` has no order, so the plan (and with it
    // the order Node returns) has to be the same one.
    let models: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT DISTINCT model FROM embeddings e WHERE model IS NOT NULL AND {VISIBLE}"
    )))
    .bind(&user)
    .bind(&ws)
    .bind(all)
    .fetch_all(db)
    .await?;
    let mut out = rows(&[text])?.remove(0);
    out["models"] = json!(models);
    Ok(Reply::ok(out))
}

/// `POST /api/knowledge/search?scope` while no embedding model is
/// configured: the route schemas, then the gate.
pub(crate) async fn search(RawQuery(raw): RawQuery, bytes: Bytes) -> Result<Reply, Failure> {
    scope_param(&query_map(raw.as_deref()))?;
    let b = body_object(&bytes)?;
    let invalid = || Failure::Validation("body".into());
    if !matches!(b.get("query"), Some(Value::String(_))) {
        return Err(invalid());
    }
    let ok = |key: &str, f: fn(&Value) -> bool| b.get(key).is_none_or(f);
    let valid = ok("mode", |v| {
        matches!(v.as_str(), Some("hybrid" | "semantic" | "keyword"))
    }) && ok("limit", Value::is_number)
        && ok("purpose", Value::is_string)
        && ok("minSimilarity", Value::is_number)
        && ok("repoIds", |v| {
            v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
        });
    if !valid {
        return Err(invalid());
    }
    Ok(embedding_refused())
}

/// `GET /api/knowledge?limit&offset&purpose&scope` (`listAll`).
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let install = scope_param(&q)?;
    let db = state.db()?;
    let limit = int_param(&q, "limit", 50);
    let offset = int_param(&q, "offset", 0);
    let purpose = q.get("purpose").filter(|p| !p.is_empty()).cloned();
    let mut details = Map::new();
    details.insert(
        "purpose".into(),
        purpose.clone().map_or(Value::Null, Value::String),
    );
    let (user, ws, all) =
        scope_or_reply!(request_scope(db, &principal, install, "list", details).await);
    let entries: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', e.id, 'purpose', e.purpose, 'sourceId', e.source_id,
                'abstract', e.abstract, 'metadata', e.metadata, 'createdAt', {})::text
           FROM embeddings e
          WHERE {VISIBLE} AND {NOT_ARCHIVED} AND ($4::text IS NULL OR e.purpose = $4)
          ORDER BY e.created_at DESC LIMIT $5 OFFSET $6",
        iso!("e.created_at")
    )))
    .bind(&user)
    .bind(&ws)
    .bind(all)
    .bind(&purpose)
    .bind(limit)
    .bind(offset)
    .fetch_all(db)
    .await?;
    let total: i32 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*)::int FROM embeddings e WHERE {VISIBLE} AND ($4::text IS NULL OR e.purpose = $4)"
    )))
    .bind(&user)
    .bind(&ws)
    .bind(all)
    .bind(&purpose)
    .fetch_one(db)
    .await?;
    let entries: Vec<Value> = rows(&entries)?.into_iter().map(metadata_or_empty).collect();
    Ok(Reply::ok(json!({
        "entries": entries,
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

/// `GET /api/knowledge/{id}?scope` (`readById`).
pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let install = scope_param(&query_map(raw.as_deref()))?;
    let db = state.db()?;
    let mut details = Map::new();
    details.insert("id".into(), Value::String(id.clone()));
    let (user, ws, all) =
        scope_or_reply!(request_scope(db, &principal, install, "read", details).await);
    let text: Option<String> = if is_uuid(&id) {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT json_build_object('id', e.id, 'content', e.content, 'abstract', e.abstract,
                    'purpose', e.purpose, 'sourceId', e.source_id, 'similarity', 1,
                    'metadata', e.metadata, 'createdAt', {})::text
               FROM embeddings e WHERE e.id = $4::uuid AND {VISIBLE} LIMIT 1",
            iso!("e.created_at")
        )))
        .bind(&user)
        .bind(&ws)
        .bind(all)
        .bind(&id)
        .fetch_optional(db)
        .await?
    } else {
        None
    };
    Ok(match text {
        Some(t) => Reply::ok(metadata_or_empty(rows(&[t])?.remove(0))),
        None => Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Knowledge entry not found" }),
        ),
    })
}

/// `GET /api/knowledge/cleanup-history?limit&scope` (`getCleanupHistory`):
/// a personal scope sees the user's runs, the install scope every run.
pub(crate) async fn cleanup_history(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let install = scope_param(&q)?;
    let db = state.db()?;
    let (user, _, all) = scope_or_reply!(
        request_scope(db, &principal, install, "cleanup-history", Map::new()).await
    );
    let limit = int_param(&q, "limit", 20);
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', c.id, 'triggeredBy', c.triggered_by, 'dryRun', c.dry_run,
                'orphanedDocuments', c.orphaned_documents, 'staleAgentOutputs', c.stale_agent_outputs,
                'shortEntries', c.short_entries, 'duplicates', c.duplicates,
                'totalRemoved', c.total_removed, 'totalBefore', c.total_before,
                'totalAfter', c.total_after, 'durationMs', c.duration_ms, 'createdAt', {})::text
           FROM cleanup_audit_log c WHERE $2 OR c.user_id = $1::uuid
          ORDER BY c.created_at DESC LIMIT $3",
        iso!("c.created_at")
    )))
    .bind(&user)
    .bind(all)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(Reply::ok(json!({ "history": rows(&texts)? })))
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
    fn hands_escapes_repeated_keys_odd_numbers_and_non_json_to_node() {
        let h = json_headers();
        let get = |rest: &str, q: Option<&str>| shape_to_node(&Method::GET, rest, q, &h, b"");
        assert!(!get("", None));
        assert!(!get(
            "",
            Some("limit=2&offset=1&purpose=memory&scope=install")
        ));
        assert!(!get("", Some("limit=007&offset=")));
        assert!(!get("", Some("scope=everything")));
        for odd in [
            "limit=abc",
            "limit=-1",
            "limit=2x",
            "offset=1.5",
            "limit=+3",
            "limit=%201",
        ] {
            assert!(get("", Some(odd)), "{odd}");
        }
        assert!(get("", Some("limit=1234567890123456")));
        assert!(get("", Some("limit=1&limit=2")));
        assert!(get("", Some("purpose=%zz")));
        assert!(get("", Some("purpose=%00")));
        assert!(get("", Some("purpose=a%00b&scope=install")));
        assert!(get("", Some("%00=x")));
        assert!(get("/a%2Db", None));
        assert!(!get("/cleanup-history", Some("limit=0")));
        let post =
            |body: &[u8], h: &HeaderMap| shape_to_node(&Method::POST, "/search", None, h, body);
        assert!(!post(br#"{"query":"x"}"#, &h));
        assert!(!post(b"[]", &h));
        assert!(post(b"{\"query\":", &h));
        assert!(post(br#"{"query":"x"}"#, &HeaderMap::new()));
    }

    #[test]
    fn space_requests_go_to_node() {
        let shared = Principal {
            user: None,
            workspace: Some(Workspace::Shared {
                id: "s".into(),
                role: "owner".into(),
                archived: false,
            }),
        };
        assert!(node_scope("/api/knowledge", &shared));
        assert!(node_scope("/api/knowledge/x", &shared));
        assert!(!node_scope("/api/knowledgebase", &shared));
        assert!(!node_scope("/api/knowledge", &Principal::ANONYMOUS));
    }

    #[test]
    fn metadata_falls_back_to_an_empty_object_like_or() {
        for falsy in [json!(null), json!(false), json!(0), json!("")] {
            assert_eq!(
                metadata_or_empty(json!({ "metadata": falsy }))["metadata"],
                json!({})
            );
        }
        let kept = json!({ "metadata": { "a": 1 } });
        assert_eq!(metadata_or_empty(kept.clone()), kept);
    }

    #[test]
    fn scope_query_accepts_the_two_literals_only() {
        let q = |v: &str| query_map(Some(&format!("scope={v}")));
        assert!(!scope_param(&query_map(None)).unwrap());
        assert!(!scope_param(&q("personal")).unwrap());
        assert!(scope_param(&q("install")).unwrap());
        assert!(scope_param(&q("")).is_err());
        assert!(scope_param(&q("Install")).is_err());
    }

    #[test]
    fn pagination_preserves_zero_and_fifteen_digit_boundary() {
        for (raw, expected) in [
            (None, 50),
            (Some("limit="), 50),
            (Some("limit=0"), 0),
            (Some("limit=000000000000001"), 1),
            (Some("limit=999999999999999"), 999_999_999_999_999),
        ] {
            assert!(!shape_to_node(
                &Method::GET,
                "",
                raw,
                &HeaderMap::new(),
                b""
            ));
            assert_eq!(int_param(&query_map(raw), "limit", 50), expected);
        }
        assert_eq!(int_param(&query_map(Some("offset=")), "offset", 0), 0);
    }

    #[test]
    fn metadata_retains_truthy_non_objects_and_missing_field() {
        for value in [
            json!(true),
            json!(-1),
            json!(0.5),
            json!("0"),
            json!([]),
            json!([null]),
        ] {
            let row = json!({"metadata": value, "content": "unchanged"});
            assert_eq!(metadata_or_empty(row.clone()), row);
        }
        assert_eq!(
            metadata_or_empty(json!({"content":"unchanged"})),
            json!({"content":"unchanged"})
        );
    }
}
