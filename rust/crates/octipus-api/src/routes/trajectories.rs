//! `/api/trajectories` (src/api/routes/trajectories.ts) over
//! `ScopedTrajectoryRepo` (src/db/repositories/scoped.ts): a member's own
//! trajectory runs, every owner's for an admin, never a shared workspace's.
//! Reads only, no Node cache (consistency audit: NATIVE-SAFE).
//!
//! A list Postgres refuses (an `outcome` that is not a `trajectory_outcome`
//! label, any `from`/`to`: Node binds `String(date)`, which Postgres cannot
//! parse) answers Node's 500 with Drizzle's `Failed query` text
//! ([`failed_list`]). A negative `limit` drops the `LIMIT` (Drizzle omits
//! one that is not `>= 0`).

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use serde_json::json;
// Every dynamic SQL string below interpolates only the constants of this module.
use sqlx::AssertSqlSafe;

use super::notes::rows;
use super::notifications::{js_parse_int, query_map};
use super::spaces::parse_js_date;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

/// One `trajectory_runs` row as Drizzle returns it (schema order).
pub(crate) const ROW_JSON: &str = r#"json_build_object(
    'id', t.id, 'userId', t.user_id, 'workspaceId', t.workspace_id, 'rootSessionId', t.root_session_id,
    'outcome', t.outcome,
    'startedAt', to_char(t.started_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'endedAt', to_char(t.ended_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'totalTokens', t.total_tokens, 'jsonlPath', t.jsonl_path, 'jsonlLine', t.jsonl_line,
    'createdAt', to_char(t.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// Owner (`$1`, NULL for an admin) and `workspaceFilter` (`$2`, the
/// principal's personal workspace or NULL).
pub(crate) const SCOPE: &str = "($1::uuid IS NULL OR t.user_id = $1::uuid)
    AND ($2::uuid IS NULL OR t.workspace_id = $2::uuid OR t.workspace_id IS NULL)
    AND (t.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = t.workspace_id AND pw.kind = 'personal'))";

const OUTCOMES: [&str; 4] = ["success", "failure", "partial", "cancelled"];

/// `query.limit ? Math.min(parseInt(query.limit, 10) || 100, 1000) : 100`.
fn limit(raw: Option<&String>) -> f64 {
    raw.filter(|v| !v.is_empty()).map_or(100.0, |v| {
        js_parse_int(v)
            .filter(|n| *n != 0.0)
            .unwrap_or(100.0)
            .min(1000.0)
    })
}

/// `String(new Date(raw))` with `TZ=UTC`, as Drizzle binds it.
fn js_date_string(raw: &str) -> String {
    // ponytail: ISO forms only (`parse_js_date`); other strings Date parses read "Invalid Date".
    parse_js_date(raw)
        .and_then(|ms| {
            #[allow(clippy::cast_possible_truncation)]
            chrono::DateTime::from_timestamp_millis(ms as i64)
        })
        .map_or_else(
            || "Invalid Date".to_owned(),
            |d| {
                d.format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)")
                    .to_string()
            },
        )
}

/// The `Failed query` message of a list Postgres refuses, `None` when it runs.
fn failed_list(
    owner: Option<&str>,
    ws: Option<&str>,
    q: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let set = |k: &str| q.get(k).filter(|v| !v.is_empty());
    let outcome = set("outcome");
    let (from, to) = (set("from"), set("to"));
    let limit = limit(q.get("limit"));
    if outcome.is_none_or(|o| OUTCOMES.contains(&o.as_str())) && from.is_none() && to.is_none() {
        return None;
    }
    let col = |c: &str| format!("\"trajectory_runs\".\"{c}\"");
    let ws_col = col("workspace_id");
    let personal = format!(
        "({ws_col} IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {ws_col} AND pw.kind = 'personal'))"
    );
    let mut params: Vec<String> = vec![];
    let mut bind = |v: String| {
        params.push(v);
        format!("${}", params.len())
    };
    let mut conds = vec![];
    if let Some(o) = owner {
        conds.push(format!("{} = {}", col("user_id"), bind(o.to_owned())));
    }
    conds.push(match ws {
        Some(w) => format!(
            "(({ws_col} = {} OR {ws_col} IS NULL) AND {personal})",
            bind(w.to_owned())
        ),
        None => personal,
    });
    if let Some(o) = outcome {
        conds.push(format!("{} = {}", col("outcome"), bind(o.clone())));
    }
    if let Some(f) = from {
        conds.push(format!(
            "{} >= {}",
            col("started_at"),
            bind(js_date_string(f))
        ));
    }
    if let Some(t) = to {
        conds.push(format!(
            "{} <= {}",
            col("started_at"),
            bind(js_date_string(t))
        ));
    }
    let filter = if conds.len() == 1 {
        conds.remove(0)
    } else {
        format!("({})", conds.join(" and "))
    };
    let lim = if limit >= 0.0 {
        format!(
            " limit {}",
            bind(octipus_models::js::number_to_string(limit))
        )
    } else {
        String::new()
    };
    Some(format!(
        "Failed query: select \"id\", \"user_id\", \"workspace_id\", \"root_session_id\", \"outcome\", \"started_at\", \"ended_at\", \"total_tokens\", \"jsonl_path\", \"jsonl_line\", \"created_at\" from \"trajectory_runs\" where {filter} order by {} desc{lim}\nparams: {}",
        col("started_at"),
        params.join(",")
    ))
}

/// `requireAuth`, then the owner and workspace binds; `Err` is the reply.
fn scope(principal: &Principal) -> Result<(Option<&str>, Option<&str>), Reply> {
    let Some(user) = principal.user.as_ref() else {
        return Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    };
    let ws = match &principal.workspace {
        // Not a space route, so never reached; Node's personal door throws.
        Some(Workspace::Shared { .. }) => {
            return Err(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Personal repositories reached with a space principal; use contentRepos(principal)" }),
            ));
        }
        Some(Workspace::Personal { id }) => Some(id.as_str()),
        None => None,
    };
    Ok(((!user.is_admin).then_some(user.id.as_str()), ws))
}

/// `GET /api/trajectories?outcome&limit&from&to`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let (owner, ws) = match scope(&principal) {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    let q = query_map(raw.as_deref());
    if let Some(error) = failed_list(owner, ws, &q) {
        return Ok(Reply::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": error }),
        ));
    }
    let outcome = q.get("outcome").filter(|o| !o.is_empty());
    // Negative: no `LIMIT` (NULL); else the cast is exact for 1..=1000.
    #[allow(clippy::cast_possible_truncation)]
    let limit = Some(limit(q.get("limit")))
        .filter(|l| *l >= 0.0)
        .map(|l| l as i64);
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM trajectory_runs t
         WHERE {SCOPE} AND ($3::trajectory_outcome IS NULL OR t.outcome = $3::trajectory_outcome)
         ORDER BY t.started_at DESC LIMIT $4"
    )))
    .bind(owner)
    .bind(ws)
    .bind(outcome)
    .bind(limit)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "trajectories": rows(&texts)? })))
}

/// `GET /api/trajectories/{id}`.
pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let (owner, ws) = match scope(&principal) {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    let text: Option<String> = if is_uuid(&id) {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM trajectory_runs t WHERE t.id = $3::uuid AND {SCOPE} LIMIT 1"
        )))
        .bind(owner)
        .bind(ws)
        .bind(&id)
        .fetch_optional(state.db()?)
        .await?
    } else {
        None
    };
    Ok(match rows(&text.into_iter().collect::<Vec<_>>())?.pop() {
        Some(row) => Reply::ok(row),
        None => Reply::status(StatusCode::NOT_FOUND, json!({ "error": "not found" })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_and_failed_lists() {
        let l = |v: &str| limit(Some(&v.to_owned()));
        assert!((limit(None) - 100.0).abs() < f64::EPSILON);
        for (raw, want) in [
            ("", 100.0),
            ("0", 100.0),
            ("abc", 100.0),
            ("2.9", 2.0),
            ("5000", 1000.0),
            ("-1", -1.0),
        ] {
            assert!((l(raw) - want).abs() < f64::EPSILON, "{raw}");
        }
        let failed = |q: &str| failed_list(None, Some("w"), &query_map(Some(q)));
        assert_eq!(failed("outcome=&from=&limit=abc"), None);
        assert_eq!(failed("outcome=success&limit=1&limit=2"), None);
        assert_eq!(failed("limit=-1"), None);
        assert!(
            failed("outcome=x&limit=-1")
                .unwrap()
                .ends_with(" desc\nparams: w,x")
        );
        // The recorded Node answers (conformance 43-history-native).
        assert_eq!(
            failed("outcome=bogus").unwrap(),
            "Failed query: select \"id\", \"user_id\", \"workspace_id\", \"root_session_id\", \"outcome\", \"started_at\", \"ended_at\", \"total_tokens\", \"jsonl_path\", \"jsonl_line\", \"created_at\" from \"trajectory_runs\" where (((\"trajectory_runs\".\"workspace_id\" = $1 OR \"trajectory_runs\".\"workspace_id\" IS NULL) AND (\"trajectory_runs\".\"workspace_id\" IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = \"trajectory_runs\".\"workspace_id\" AND pw.kind = 'personal'))) and \"trajectory_runs\".\"outcome\" = $2) order by \"trajectory_runs\".\"started_at\" desc limit $3\nparams: w,bogus,100"
        );
        assert!(failed("from=2099-03-02&limit=5").unwrap().ends_with(
            "params: w,Mon Mar 02 2099 00:00:00 GMT+0000 (Coordinated Universal Time),5"
        ));
        assert!(
            failed("from=x")
                .unwrap()
                .ends_with("params: w,Invalid Date,100")
        );
        let member = failed_list(Some("u"), None, &query_map(Some("to=x"))).unwrap();
        assert!(member.contains("where (\"trajectory_runs\".\"user_id\" = $1 and (\"trajectory_runs\".\"workspace_id\" IS NULL"));
    }
}
