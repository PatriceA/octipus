//! Per-plugin usage, runs, "Delete my data" and companion downloads
//! (src/api/routes/plugin-packages.ts on plugin-usage-repository.ts,
//! host-agent.ts and companions.ts).

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Out, Params, admin_denied, db, find_row, has_scope, invalid, max_len, name_ok, ok,
    package_audit, param, query_map, reply, runtime, store, user_denied, user_id,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal};

/// `DEFAULT_RUN_ROLE`.
const DEFAULT_RUN_ROLE: &str = "research";

/// One user's usage row before totals.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct UserUsage {
    pub(super) user_id: String,
    pub(super) model_calls: i64,
    pub(super) runs: i64,
    pub(super) tokens: f64,
    pub(super) cost: f64,
}

/// `pluginUsageRepository.usage`'s aggregation: cost rows and run counts by
/// user, sorted by cost then tokens (largest first); totals over all.
pub(super) fn aggregate(
    cost_rows: &[(String, i64, f64, f64, f64)],
    run_rows: &[(String, i64)],
) -> Value {
    let mut by: Vec<UserUsage> = Vec::new();
    let entry = |id: &str, by: &mut Vec<UserUsage>| -> usize {
        if let Some(i) = by.iter().position(|u| u.user_id == id) {
            return i;
        }
        by.push(UserUsage {
            user_id: id.to_owned(),
            model_calls: 0,
            runs: 0,
            tokens: 0.0,
            cost: 0.0,
        });
        by.len() - 1
    };
    let (mut input, mut output) = (0.0, 0.0);
    for (u, calls, i, o, c) in cost_rows {
        let k = entry(u, &mut by);
        by[k].model_calls += calls;
        by[k].tokens += i + o;
        by[k].cost += c;
        input += i;
        output += o;
    }
    for (u, n) in run_rows {
        let k = entry(u, &mut by);
        by[k].runs += n;
    }
    // A stable sort, as `Array.prototype.sort`.
    by.sort_by(|a, b| {
        b.cost
            .partial_cmp(&a.cost)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                b.tokens
                    .partial_cmp(&a.tokens)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    let num = |f: f64| {
        serde_json::Number::from_f64(f).map_or(Value::Null, |n| {
            octipus_models::js::normalize(Value::Number(n))
        })
    };
    json!({
        "modelCalls": by.iter().map(|u| u.model_calls).sum::<i64>(),
        "runs": by.iter().map(|u| u.runs).sum::<i64>(),
        "inputTokens": num(input),
        "outputTokens": num(output),
        "cost": num(by.iter().map(|u| u.cost).sum()),
        "byUser": by.iter().map(|u| json!({
            "userId": u.user_id, "modelCalls": u.model_calls, "runs": u.runs,
            "tokens": num(u.tokens), "cost": num(u.cost),
        })).collect::<Vec<_>>(),
    })
}

/// `Math.min(365, Math.max(1, Number(days ?? 30) || 30))`.
pub(super) fn days_of(raw: Option<&str>) -> i64 {
    let n = raw.map_or(30, |d| d.parse::<i64>().unwrap_or(0));
    if n == 0 { 30 } else { n.clamp(1, 365) }
}

/// `usageOf(name, days, userId)`: `PluginUsageView`.
async fn usage_of(
    db: &PgPool,
    name: &str,
    days_raw: Option<&str>,
    user: Option<&str>,
) -> Result<Value, Failure> {
    let days = days_of(days_raw);
    let since = (chrono::Utc::now() - chrono::Duration::days(days))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let request_type = format!("plugin:{name}");
    let cost: Vec<(String, i64, f64, f64, f64)> = sqlx::query_as(
        "SELECT user_id::text,
                (count(*) FILTER (WHERE request_type = $1))::bigint,
                coalesce(sum(input_tokens), 0)::float8, coalesce(sum(output_tokens), 0)::float8,
                coalesce(sum(total_cost), 0)::float8
         FROM cost_log
         WHERE created_at >= $2::timestamptz AND ($3::uuid IS NULL OR user_id = $3::uuid)
           AND (request_type = $1 OR session_id IN (
             SELECT (payload->>'sessionId')::uuid FROM background_jobs
             WHERE kind = 'agent' AND payload->>'plugin' = $4 AND ($3::uuid IS NULL OR user_id = $3::uuid)))
         GROUP BY user_id",
    )
    .bind(&request_type)
    .bind(&since)
    .bind(user)
    .bind(name)
    .fetch_all(db)
    .await?;
    let runs: Vec<(String, i64)> = sqlx::query_as(
        "SELECT user_id::text, count(*)::bigint FROM background_jobs
         WHERE kind = 'agent' AND payload->>'plugin' = $1 AND ($2::uuid IS NULL OR user_id = $2::uuid)
           AND created_at >= $3::timestamptz
         GROUP BY user_id",
    )
    .bind(name)
    .bind(user)
    .bind(&since)
    .fetch_all(db)
    .await?;
    let totals = aggregate(&cost, &runs);
    let (bytes, entries, by_user) = store::usage(db, name, user).await?;
    let quota = store::quota_of(db, name).await?;
    let mut out = json!({
        "name": name, "days": days,
        "since": since,
        "scope": if user.is_none() { "all" } else { "me" },
        "modelCalls": totals["modelCalls"], "runs": totals["runs"],
        "inputTokens": totals["inputTokens"], "outputTokens": totals["outputTokens"], "cost": totals["cost"],
    });
    let mut st = json!({ "bytes": bytes, "entries": entries, "quotaBytes": quota });
    if user.is_none() {
        out["byUser"] = totals["byUser"].clone();
        st["byUser"] = by_user.into();
    }
    out["store"] = st;
    Ok(out)
}

/// `^[0-9]{1,3}$` of `days`.
fn days_query(uri: &Uri) -> Result<Option<String>, Failure> {
    let q = query_map(uri.query());
    match q.get("days") {
        None => Ok(None),
        Some(d) if (1..=3).contains(&d.len()) && d.bytes().all(|c| c.is_ascii_digit()) => {
            Ok(Some(d.clone()))
        }
        Some(_) => Err(invalid("query")),
    }
}

fn name_param(p: &Params) -> Result<&str, Failure> {
    let n = param(p, "name");
    if name_ok(n) {
        Ok(n)
    } else {
        Err(invalid("params"))
    }
}

/// `GET /api/plugin-packages/{name}/usage` (admins).
pub(crate) async fn usage_all(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let name = name_param(&p)?;
    let days = days_query(&uri)?;
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    Ok(ok(
        usage_of(&db(&state)?, name, days.as_deref(), None).await?
    ))
}

/// `GET /api/plugin-packages/{name}/usage/me`.
pub(crate) async fn usage_me(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let name = name_param(&p)?;
    let days = days_query(&uri)?;
    if let Some(r) = user_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    Ok(ok(usage_of(
        &db(&state)?,
        name,
        days.as_deref(),
        Some(user_id(&principal)),
    )
    .await?))
}

/// `listRunningRuns`: running or queued runs, personal only, newest first.
async fn running_runs(
    db: &PgPool,
    plugin: &str,
    user: Option<&str>,
) -> Result<Vec<Value>, Failure> {
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT id::text, user_id::text,
                to_char(coalesce(started_at, created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                payload::text, title
         FROM background_jobs
         WHERE kind = 'agent' AND status IN ('running', 'queued') AND payload->>'plugin' = $1
           AND (workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = workspace_id AND pw.kind = 'personal'))
           AND ($2::uuid IS NULL OR user_id = $2::uuid)
         ORDER BY seq DESC LIMIT 200",
    )
    .bind(plugin)
    .bind(user)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, user_id, started, payload, title)| {
            let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
            let role = payload.get("role").and_then(Value::as_str).unwrap_or(DEFAULT_RUN_ROLE).to_owned();
            json!({ "id": id, "userId": user_id, "startedAt": started, "role": role, "title": title })
        })
        .collect())
}

/// `GET /api/plugin-packages/{name}/runs?status=running` (admins).
pub(crate) async fn runs(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let name = name_param(&p)?;
    let q = query_map(uri.query());
    let status = q.get("status");
    if status.is_some_and(|s| !max_len(s, 20)) {
        return Err(invalid("query"));
    }
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    if status.is_some_and(|s| s != "running") {
        return Ok(reply(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Only status=running is listed" }),
        ));
    }
    Ok(ok(Value::Array(
        running_runs(&db(&state)?, name, None).await?,
    )))
}

/// `^[0-9a-f-]{36}$`i.
fn run_id_ok(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
}

/// `DELETE /api/plugin-packages/{name}/runs/{id}`: the starter, or an admin.
pub(crate) async fn cancel_run(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
) -> Out {
    let (name, id) = (name_param(&p)?, param(&p, "id"));
    if !max_len(id, 64) {
        return Err(invalid("params"));
    }
    if let Some(r) = user_denied(&state, &principal, &method, &headers, "api:write").await? {
        return Ok(r);
    }
    let not_found = || {
        reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "Run not found", "code": "not_found" }),
        )
    };
    if !run_id_ok(id) {
        return Ok(not_found());
    }
    let db = db(&state)?;
    let user = user_id(&principal).to_owned();
    let admin = principal.is_admin() && has_scope(&principal, "api:admin");
    let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT kind, status, user_id::text, payload->>'plugin' FROM background_jobs WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_optional(&db)
    .await?;
    let Some((kind, status, owner, plugin)) = row else {
        return Ok(not_found());
    };
    if kind != "agent" || plugin.as_deref() != Some(name) || (!admin && owner != user) {
        return Ok(not_found());
    }
    if status != "running" && status != "queued" {
        return Ok(reply(
            StatusCode::CONFLICT,
            json!({ "error": format!("The run is {status}, not running"), "code": "not_running" }),
        ));
    }
    let reason = if user == owner {
        "Cancelled by the user"
    } else {
        "Cancelled by an admin"
    };
    // ponytail: no plugin background run executes in this process yet (the
    // host API's `agent:run`, plugin_host.rs); the row is closed as Node's
    // `backgroundJobRepository.finish` does (a running row only).
    sqlx::query(
        "UPDATE background_jobs SET status = 'cancelled', result = NULL, result_ref = NULL, error = $2,
                finished_at = now(), updated_at = now()
         WHERE id = $1::uuid AND status = 'running'",
    )
    .bind(id)
    .bind(reason)
    .execute(&db)
    .await?;
    package_audit(
        &db,
        &user,
        "run_cancelled",
        name,
        json!({ "runId": id, "runUser": owner, "byAdmin": owner != user }),
    )
    .await?;
    Ok(ok(json!({ "id": id, "status": "cancelled" })))
}

/// `GET /api/plugin-packages/my-usage`: the caller's own use of each plugin.
pub(crate) async fn my_usage(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let days = days_query(&uri)?;
    if let Some(r) = user_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    let db = db(&state)?;
    let user = user_id(&principal).to_owned();
    let mut rows: Vec<(String, Value, bool)> = sqlx::query_as::<_, (String, String, bool)>(
        "SELECT name, manifest::text, enabled FROM plugin_packages",
    )
    .fetch_all(&db)
    .await?
    .into_iter()
    .map(|(n, m, e)| (n, serde_json::from_str(&m).unwrap_or(Value::Null), e))
    .collect();
    // ponytail: code-unit order; Node's localeCompare agrees for [a-z0-9-] names except '-' vs digits.
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let stored: HashMap<String, (i64, i64)> = store::usage_of_user(&db, &user).await?;
    let mut out = Vec::new();
    for (name, manifest, enabled) in rows {
        let mine = stored.get(&name);
        if !enabled && mine.is_none() {
            continue;
        }
        let usage = usage_of(&db, &name, days.as_deref(), Some(&user)).await?;
        let runs = if enabled {
            running_runs(&db, &name, Some(&user)).await?
        } else {
            Vec::new()
        };
        if usage["modelCalls"] == 0 && usage["runs"] == 0 && runs.is_empty() && mine.is_none() {
            continue;
        }
        let quota = store::quota_of_manifest(&manifest);
        let st = if manifest.get("store").is_some_and(|s| !s.is_null()) || mine.is_some() {
            json!({ "bytes": mine.map_or(0, |m| m.0), "entries": mine.map_or(0, |m| m.1), "quotaBytes": quota })
        } else {
            Value::Null
        };
        out.push(json!({ "name": name, "title": manifest.get("title"), "usage": usage, "runs": runs, "store": st }));
    }
    Ok(ok(Value::Array(out)))
}

/// `^(personal|<uuid>)$`.
fn workspace_query_ok(w: &str) -> bool {
    w == "personal" || crate::pipeline::workspace::is_uuid(w)
}

/// `DELETE /api/plugin-packages/{name}/store/me?workspace`: "Delete my data".
pub(crate) async fn delete_my_store(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Out {
    let name = name_param(&p)?;
    let q = query_map(uri.query());
    let ws = q.get("workspace");
    if ws.is_some_and(|w| !workspace_query_ok(w)) {
        return Err(invalid("query"));
    }
    if let Some(r) = user_denied(&state, &principal, &method, &headers, "api:write").await? {
        return Ok(r);
    }
    let db = db(&state)?;
    let user = user_id(&principal).to_owned();
    let scope = ws.map(|w| {
        if w == "personal" {
            None
        } else {
            Some(w.as_str())
        }
    });
    let (entries, bytes) = store::delete_user(&db, name, &user, scope).await?;
    let shown = match scope {
        None => "all".to_owned(),
        Some(None) => "personal".to_owned(),
        Some(Some(w)) => w.to_owned(),
    };
    super::audit(
        &db,
        &user,
        "settings_changed",
        "plugin_package",
        name,
        json!({ "op": "store_deleted_by_user", "entries": entries, "bytes": bytes, "workspace": shown }),
    )
    .await?;
    Ok(ok(
        json!({ "name": name, "entries": entries, "bytes": bytes }),
    ))
}

const MAX_COMPANION_BUNDLE_BYTES: u64 = 8 * 1024 * 1024;

/// `companionFile`: every component a real directory, the leaf a regular file within `limit`.
pub(super) fn companion_file(
    dir: &std::path::Path,
    rel: &str,
    limit: u64,
) -> Result<Vec<u8>, String> {
    if !octipus_plugins::manifest::is_plain_relative_path(rel) {
        return Err("Invalid companion path".into());
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let mut current = dir.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        current.push(part);
        let info = std::fs::symlink_metadata(&current).map_err(|e| e.to_string())?;
        let last = i == parts.len() - 1;
        if info.file_type().is_symlink()
            || (if last {
                !info.is_file()
            } else {
                !info.is_dir()
            })
        {
            return Err(format!(
                "Companion file is not a regular package file: {rel}"
            ));
        }
        if last && info.len() > limit {
            return Err(format!("Companion file exceeds size limit: {rel}"));
        }
    }
    let bytes = std::fs::read(&current).map_err(|e| e.to_string())?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        return Err(format!("Companion file exceeds size limit: {rel}"));
    }
    Ok(bytes)
}

/// `GET /api/plugin-packages/{name}/companions/{id}/{file}` (admins).
#[allow(clippy::too_many_lines)] // Node's handler, step by step
pub(crate) async fn companion(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
) -> Out {
    let (name, id, file) = (param(&p, "name"), param(&p, "id"), param(&p, "file"));
    let id_ok = (1..=40).contains(&id.len())
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
    if !name_ok(name) || !id_ok || !(file == "bundle" || file == "guide") {
        return Err(invalid("params"));
    }
    if let Some(r) = admin_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    let rt = runtime(&state).await?;
    let row = find_row(&rt, name).await?;
    let companion = row.as_ref().and_then(|r| {
        r.manifest
            .get("companions")?
            .as_array()?
            .iter()
            .find(|c| c.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
    });
    let (Some(row), Some(companion)) = (row, companion) else {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "No such companion" }),
        ));
    };
    let unverified = || {
        reply(
            StatusCode::CONFLICT,
            json!({ "error": "Companion files could not be verified" }),
        )
    };
    match rt.svc.check_before_start(&row.name).await {
        Ok(Some(problem)) => return Ok(reply(StatusCode::CONFLICT, json!({ "error": problem }))),
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(%err, plugin = %row.name, "Companion download failed");
            return Ok(unverified());
        }
    }
    let bundle = file == "bundle";
    let rel = companion
        .get(if bundle { "bundle" } else { "guide" })
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let dir = rt.svc.package_dir(&row.name);
    let (name2, version) = (row.name.clone(), row.version.clone());
    let read = tokio::task::spawn_blocking(move || {
        let bytes = companion_file(
            &dir,
            &rel,
            if bundle {
                MAX_COMPANION_BUNDLE_BYTES
            } else {
                65_536
            },
        )?;
        let hash = octipus_plugins::integrity::hash_package_content(&dir, &name2, &version, false)
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((bytes, hash))
    })
    .await
    .map_err(|e| Failure::internal(e.to_string()))?;
    let (bytes, hash) = match read {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(%err, plugin = %row.name, "Companion download failed");
            return Ok(unverified());
        }
    };
    if Some(hash.as_str()) != row.content_hash.as_deref() {
        return Ok(reply(
            StatusCode::CONFLICT,
            json!({ "error": "Package content changed; review it again" }),
        ));
    }
    let filename = format!(
        "{}-{id}-{}{}",
        row.name,
        row.version,
        if bundle { ".tar.gz" } else { "-setup.md" }
    );
    let mut res = Response::new(Body::from(bytes));
    for (k, v) in [
        (
            "content-type",
            if bundle {
                "application/gzip"
            } else {
                "text/markdown; charset=utf-8"
            }
            .to_owned(),
        ),
        (
            "content-disposition",
            format!("attachment; filename=\"{filename}\""),
        ),
        ("x-content-type-options", "nosniff".to_owned()),
        ("cache-control", "no-store".to_owned()),
        (
            "content-security-policy",
            "default-src 'none'; sandbox".to_owned(),
        ),
    ] {
        if let Ok(v) = HeaderValue::from_str(&v) {
            res.headers_mut().insert(k, v);
        }
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_aggregation() {
        let cost = vec![
            ("a".to_owned(), 2, 10.0, 5.0, 0.5),
            ("b".to_owned(), 0, 100.0, 0.0, 0.5),
            ("c".to_owned(), 1, 1.0, 1.0, 2.0),
        ];
        let runs = vec![("a".to_owned(), 3), ("d".to_owned(), 1)];
        let v = aggregate(&cost, &runs);
        assert_eq!(v["modelCalls"], 3);
        assert_eq!(v["runs"], 4);
        assert_eq!(v["inputTokens"], 111);
        assert_eq!(v["outputTokens"], 6);
        assert_eq!(v["cost"], 3);
        let order: Vec<_> = v["byUser"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["userId"].as_str().unwrap())
            .collect();
        // cost desc, then tokens desc: c (2), b (0.5, 100 tokens), a (0.5, 15), d (0).
        assert_eq!(order, ["c", "b", "a", "d"]);
        assert_eq!(
            aggregate(&[], &[]),
            json!({"modelCalls": 0, "runs": 0, "inputTokens": 0, "outputTokens": 0, "cost": 0, "byUser": []})
        );
        assert_eq!(days_of(None), 30);
        assert_eq!(days_of(Some("0")), 30);
        assert_eq!(days_of(Some("999")), 365);
        assert_eq!(days_of(Some("7")), 7);
    }

    #[test]
    fn ids_and_companions() {
        assert!(run_id_ok("0f8fad5b-d9cb-469f-a165-70867728950e"));
        assert!(!run_id_ok("<uuid:1>"));
        assert!(workspace_query_ok("personal"));
        assert!(!workspace_query_ok("all"));
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("c")).unwrap();
        std::fs::write(tmp.path().join("c/guide.md"), "# hi").unwrap();
        assert_eq!(
            companion_file(tmp.path(), "c/guide.md", 100).unwrap(),
            b"# hi"
        );
        assert!(companion_file(tmp.path(), "c/guide.md", 2).is_err());
        assert!(companion_file(tmp.path(), "../x", 100).is_err());
        assert!(companion_file(tmp.path(), "c", 100).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("c"), tmp.path().join("l")).unwrap();
            assert!(companion_file(tmp.path(), "l/guide.md", 100).is_err());
        }
    }
}
