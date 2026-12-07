//! `/api/evaluations` (src/api/routes/evaluations.ts): the stored model
//! conformance and eval runs (`evaluationRepository`), and the fixed lists of
//! datasets and evaluators.
//!
//! Node keeps `GET /status` and both `run` POSTs: they read and fill the
//! in-process job map (`activeJobs`) that the background runs report to
//! (consistency audit re-check, item 4f-5). Node also answers a run id that
//! is not a uuid (its Postgres error) and a `limit` that is not plain digits
//! (`parseInt` to `NaN` or a negative limit reaches the database).

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::{Method, StatusCode};
use octipus_models::js;
use serde_json::{Map, Value, json};

use super::notes::rows;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

/// `STANDARD_DATASETS` (src/models/evaluation/datasets.ts): name, items.
const DATASETS: [(&str, u32); 4] = [
    ("generalQA", 5),
    ("toolCalling", 5),
    ("instructionFollowing", 5),
    ("codeGeneration", 5),
];

/// `ALL_EVALUATORS` (src/models/evaluation/evaluators.ts): name, description.
const EVALUATORS: [(&str, &str); 8] = [
    (
        "relevance",
        "LLM-as-judge: rates how relevant the response is to the question",
    ),
    (
        "faithfulness",
        "LLM-as-judge: rates if the response is grounded in the provided context",
    ),
    (
        "coherence",
        "LLM-as-judge: rates the coherence and logical structure of the response",
    ),
    (
        "format-compliance",
        "Programmatic check: validates output format matches expected format (JSON, bullets, etc.)",
    ),
    (
        "latency",
        "Programmatic check: scores based on response latency thresholds",
    ),
    (
        "tool-accuracy",
        "Programmatic check: compares expected vs actual tool calls (name, arg keys, arg values)",
    ),
    (
        "instruction-following",
        "LLM-as-judge: rates how well the response follows system prompt and constraints",
    ),
    (
        "completeness",
        "LLM-as-judge: rates how completely the response addresses all parts of the question",
    ),
];

const TS: &str = "to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')";

// ── hand-over ────────────────────────────────────────────────────────────

/// Whether Node answers this request (`rest` follows `/api/evaluations`).
pub(crate) fn to_node(method: &Method, rest: &str, query: Option<&str>) -> bool {
    if rest.contains('%') || *method != Method::GET || rest == "/status" {
        return true;
    }
    if let Some(id) = rest
        .strip_prefix("/eval/runs/")
        .or_else(|| rest.strip_prefix("/conformance/runs/"))
    {
        return !is_uuid(id);
    }
    if rest == "/eval/runs" || rest == "/conformance/runs" {
        return !plain_limit(query);
    }
    false
}

/// A query of at most one `limit` of 1–9 plain digits and nothing else.
fn plain_limit(query: Option<&str>) -> bool {
    let Some(q) = query.filter(|q| !q.is_empty()) else {
        return true;
    };
    let Ok(pairs) = serde_urlencoded::from_str::<Vec<(String, String)>>(q) else {
        return false;
    };
    pairs.len() == 1
        && pairs[0].0 == "limit"
        && (1..=9).contains(&pairs[0].1.len())
        && pairs[0].1.bytes().all(|b| b.is_ascii_digit())
}

/// `query.limit ? parseInt(query.limit, 10) : 20` (digits checked by [`to_node`]).
fn limit(raw: Option<&str>) -> i64 {
    super::notifications::query_map(raw)
        .get("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(20)
}

// ── helpers ──────────────────────────────────────────────────────────────

fn user(p: &Principal) -> Option<&crate::pipeline::User> {
    p.user.as_ref()
}

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

/// One run row as Drizzle selects it.
fn eval_json() -> String {
    format!(
        "json_build_object('id', id, 'userId', user_id, 'name', name, 'model', model,
         'datasetName', dataset_name, 'evaluators', evaluators, 'results', results,
         'summary', summary, 'createdAt', {TS})::text"
    )
}

fn conformance_json() -> String {
    format!(
        "json_build_object('id', id, 'userId', user_id, 'models', models, 'results', results,
         'summary', summary, 'createdAt', {TS})::text"
    )
}

/// `run.userId !== user.id && !user.isAdmin`: 403; a missing run 404.
fn owned(run: Option<Value>, user: &crate::pipeline::User) -> Reply {
    match run {
        None => Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Not found" })),
        Some(r) if r["userId"].as_str() != Some(&user.id) && !user.is_admin => {
            Reply::status(StatusCode::FORBIDDEN, json!({ "error": "Access denied" }))
        }
        Some(r) => Reply::ok(r),
    }
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `GET /api/evaluations/conformance/runs?limit`.
pub(crate) async fn conformance_runs(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = user(&principal) else {
        return Ok(unauthenticated());
    };
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM conformance_runs WHERE user_id = $1::uuid ORDER BY created_at DESC LIMIT $2",
        conformance_json()
    )))
    .bind(&user.id)
    .bind(limit(raw.as_deref()))
    .fetch_all(state.db()?)
    .await?;
    let runs: Vec<Value> = rows(&texts)?
        .into_iter()
        .map(|r| {
            json!({
                "id": r["id"], "models": r["models"], "summary": r["summary"],
                "results": r["results"], "createdAt": r["createdAt"],
            })
        })
        .collect();
    Ok(Reply::ok(json!({ "runs": runs })))
}

/// `GET /api/evaluations/conformance/runs/{id}`.
pub(crate) async fn conformance_run(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = user(&principal) else {
        return Ok(unauthenticated());
    };
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM conformance_runs WHERE id = $1::uuid LIMIT 1",
        conformance_json()
    )))
    .bind(&id)
    .fetch_optional(state.db()?)
    .await?;
    let run = rows(&text.into_iter().collect::<Vec<_>>())?.pop();
    Ok(owned(run, user))
}

/// `GET /api/evaluations/eval/runs?limit`.
pub(crate) async fn eval_runs(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(user) = user(&principal) else {
        return Ok(unauthenticated());
    };
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM eval_runs WHERE user_id = $1::uuid ORDER BY created_at DESC LIMIT $2",
        eval_json()
    )))
    .bind(&user.id)
    .bind(limit(raw.as_deref()))
    .fetch_all(state.db()?)
    .await?;
    let runs: Vec<Value> = rows(&texts)?
        .into_iter()
        .map(|r| {
            json!({
                "id": r["id"], "name": r["name"], "model": r["model"], "dataset": r["datasetName"],
                "evaluators": r["evaluators"], "scores": r["summary"], "results": r["results"],
                "createdAt": r["createdAt"],
            })
        })
        .collect();
    Ok(Reply::ok(json!({ "runs": runs })))
}

/// `GET /api/evaluations/eval/runs/{id}`.
pub(crate) async fn eval_run(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = user(&principal) else {
        return Ok(unauthenticated());
    };
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM eval_runs WHERE id = $1::uuid LIMIT 1",
        eval_json()
    )))
    .bind(&id)
    .fetch_optional(state.db()?)
    .await?;
    let run = rows(&text.into_iter().collect::<Vec<_>>())?.pop();
    Ok(owned(run, user))
}

/// `GET /api/evaluations/eval/datasets`.
pub(crate) async fn datasets(Extension(principal): Extension<Principal>) -> Reply {
    if user(&principal).is_none() {
        return unauthenticated();
    }
    let list: Vec<Value> = DATASETS
        .iter()
        .map(|(name, count)| json!({ "name": name, "count": count }))
        .collect();
    Reply::ok(json!({ "datasets": list }))
}

/// `GET /api/evaluations/eval/evaluators`.
pub(crate) async fn evaluators(Extension(principal): Extension<Principal>) -> Reply {
    if user(&principal).is_none() {
        return unauthenticated();
    }
    let list: Vec<Value> = EVALUATORS
        .iter()
        .map(|(name, description)| json!({ "name": name, "description": description }))
        .collect();
    Reply::ok(json!({ "evaluators": list }))
}

/// `GET /api/evaluations/eval/summary`: `getEvalSummary`.
pub(crate) async fn summary(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = user(&principal) else {
        return Ok(unauthenticated());
    };
    let texts: Vec<String> = sqlx::query_scalar(
        "SELECT json_build_object('model', model, 'summary', summary)::text
         FROM eval_runs WHERE user_id = $1::uuid ORDER BY created_at DESC",
    )
    .bind(&user.id)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "summary": aggregate(&rows(&texts)?) })))
}

/// Per evaluator: score sum, pass count, count.
type Sums = Vec<(String, [f64; 3])>;

/// `Math.round(x * 1000) / 1000`.
fn round3(x: f64) -> f64 {
    (x * 1000.0 + 0.5).floor() / 1000.0
}

/// Per model, per evaluator: count-weighted mean and pass rate over the runs
/// (each `{ model, summary }`), in first-seen order.
// ponytail: a model or evaluator name that is an array index ("1") comes
// first in JavaScript's key order; `js::normalize` reorders the output the
// same way.
fn aggregate(runs: &[Value]) -> Value {
    // model -> evaluator -> (scoreSum, passCount, count)
    let mut acc: Vec<(String, Sums)> = vec![];
    for run in runs {
        let model = run["model"].as_str().unwrap_or_default().to_owned();
        let at = acc
            .iter()
            .position(|(m, _)| *m == model)
            .unwrap_or_else(|| {
                acc.push((model, vec![]));
                acc.len() - 1
            });
        let per = &mut acc[at].1;
        for (evaluator, stats) in run["summary"].as_object().into_iter().flatten() {
            let num = |k: &str| stats[k].as_f64().unwrap_or(f64::NAN);
            let (mean, pass, count) = (num("mean"), num("passRate"), num("count"));
            let slot = per
                .iter()
                .position(|(e, _)| e == evaluator)
                .unwrap_or_else(|| {
                    per.push((evaluator.clone(), [0.0; 3]));
                    per.len() - 1
                });
            let a = &mut per[slot].1;
            a[0] += mean * count;
            a[1] += (pass * count + 0.5).floor();
            a[2] += count;
        }
    }
    let mut out = Map::new();
    for (model, per) in acc {
        let mut m = Map::new();
        for (evaluator, [sum, pass, count]) in per {
            let ratio = |x: f64| if count > 0.0 { round3(x / count) } else { 0.0 };
            m.insert(
                evaluator,
                json!({ "mean": js::number(ratio(sum)), "passRate": js::number(ratio(pass)), "count": js::number(count) }),
            );
        }
        out.insert(model, Value::Object(m));
    }
    js::normalize(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::{aggregate, plain_limit, to_node};
    use axum::http::Method;
    use serde_json::json;

    #[test]
    fn summary_weights_by_count_and_rounds_like_math_round() {
        let runs = [
            json!({ "model": "m", "summary": { "relevance": { "mean": 0.5, "passRate": 0.5, "count": 2 } } }),
            json!({ "model": "m", "summary": { "relevance": { "mean": 1, "passRate": 1, "count": 1 } } }),
        ];
        assert_eq!(
            aggregate(&runs),
            json!({ "m": { "relevance": { "mean": 0.667, "passRate": 0.667, "count": 3 } } })
        );
        assert_eq!(aggregate(&[]), json!({}));
    }

    #[test]
    fn job_map_routes_and_odd_inputs_stay_with_node() {
        assert!(to_node(&Method::GET, "/status", None));
        assert!(to_node(&Method::POST, "/eval/run", None));
        assert!(to_node(&Method::GET, "/eval/runs/nope", None));
        assert!(!to_node(
            &Method::GET,
            "/eval/runs/00000000-0000-0000-0000-000000000000",
            None
        ));
        assert!(plain_limit(Some("limit=5")));
        assert!(!plain_limit(Some("limit=-1")));
        assert!(!plain_limit(Some("limit=5&limit=6")));
        assert!(!plain_limit(Some("x=1")));
    }
}
