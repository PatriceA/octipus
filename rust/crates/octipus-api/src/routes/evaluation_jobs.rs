//! The job half of `/api/evaluations` (src/api/routes/evaluations.ts):
//! `GET /status` and the two background runs, `POST /conformance/run`
//! (src/models/testing/conformance.ts) and `POST /eval/run`
//! (src/models/evaluation: datasets, evaluators, runner).
//!
//! Jobs live in one process-wide map, as Node's `activeJobs`: each belongs to
//! the user who started it, `/status` shows only the caller's, and finished
//! jobs older than 5 minutes are dropped when anyone reads `/status`.
//!
//! Provider calls go straight to the row's provider (Node bypasses the
//! circuit breaker here too) and are recorded in `cost_log`; the judge's
//! calls are install-funded (`withInstallUsage`).

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use octipus_models::content::Content;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::resolve::{Requester, is_registered_model, resolve_by_name};
use octipus_models::{
    Completion, Funding, Media, MediaKind, Message, Provider, Request, ToolCall, ToolSpec,
};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::openai_compat::UsageLog;

// ── the job map ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Job {
    id: String,
    kind: &'static str,
    user: String,
    started: DateTime<Utc>,
    model: Option<String>,
    dataset: Option<String>,
    status: &'static str,
    result: Option<Value>,
    error: Option<String>,
}

impl Job {
    /// `{ id, ...job }` (undefined keys left out).
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(self.id));
        m.insert("type".into(), json!(self.kind));
        m.insert("userId".into(), json!(self.user));
        m.insert(
            "startedAt".into(),
            json!(self.started.to_rfc3339_opts(SecondsFormat::Millis, true)),
        );
        if let Some(v) = &self.model {
            m.insert("model".into(), json!(v));
        }
        if let Some(v) = &self.dataset {
            m.insert("dataset".into(), json!(v));
        }
        m.insert("status".into(), json!(self.status));
        if let Some(v) = &self.result {
            m.insert("result".into(), v.clone());
        }
        if let Some(v) = &self.error {
            m.insert("error".into(), json!(v));
        }
        Value::Object(m)
    }
}

/// `activeJobs`, in insertion order.
static JOBS: LazyLock<Mutex<Vec<Job>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn jobs() -> std::sync::MutexGuard<'static, Vec<Job>> {
    // A panic while holding it leaves a usable list: recover it.
    JOBS.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn base36(mut n: u128) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = vec![];
    loop {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// `job-<ms base36>-<4 random base36>`.
fn job_id() -> String {
    let ms = u128::try_from(Utc::now().timestamp_millis()).unwrap_or_default();
    let rand = base36(uuid::Uuid::new_v4().as_u128() % 36u128.pow(4));
    format!("job-{}-{rand:0>4}", base36(ms))
}

/// The caller's running job, if any: the 409 both runs answer.
fn already_running(user: &str) -> Option<Reply> {
    jobs()
        .iter()
        .find(|j| j.user == user && j.status == "running")
        .map(|j| {
            Reply::status(
                StatusCode::CONFLICT,
                json!({ "error": "An evaluation is already running", "type": j.kind }),
            )
        })
}

fn start(kind: &'static str, user: &str, model: Option<String>, dataset: Option<String>) -> String {
    let id = job_id();
    jobs().push(Job {
        id: id.clone(),
        kind,
        user: user.to_owned(),
        started: Utc::now(),
        model,
        dataset,
        status: "running",
        result: None,
        error: None,
    });
    id
}

fn finish(id: &str, outcome: Result<Value, String>) {
    if let Some(j) = jobs().iter_mut().find(|j| j.id == id) {
        match outcome {
            Ok(v) => {
                j.status = "completed";
                j.result = Some(v);
            }
            Err(e) => {
                j.status = "failed";
                j.error = Some(e);
            }
        }
    }
}

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

fn bad_request(message: &str) -> Reply {
    Reply::status(StatusCode::BAD_REQUEST, json!({ "error": message }))
}

/// `GET /api/evaluations/status`.
pub(crate) async fn status(Extension(p): Extension<Principal>) -> Reply {
    let Some(user) = &p.user else {
        return unauthenticated();
    };
    let mut list = jobs();
    let mine: Vec<Job> = list.iter().filter(|j| j.user == user.id).cloned().collect();
    let now = Utc::now();
    list.retain(|j| j.status == "running" || (now - j.started).num_milliseconds() <= 300_000);
    drop(list);
    let running = mine.iter().find(|j| j.status == "running");
    // Stable sort, newest first (`.sort((a, b) => b - a)[0]`).
    let mut done: Vec<&Job> = mine.iter().filter(|j| j.status != "running").collect();
    done.sort_by_key(|j| std::cmp::Reverse(j.started));
    let job = running.or(done.first().copied()).map(Job::to_json);
    Reply::ok(json!({ "running": running.is_some(), "job": job }))
}

// ── body schemas (`t.Object`, 422 on a mismatch) ────────────────────────

fn body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(Failure::Validation("body".into())),
    }
}

fn opt_strings(b: &Map<String, Value>, k: &str) -> Result<Option<Vec<String>>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(Some)
            .ok_or_else(|| Failure::Validation("body".into())),
        Some(_) => Err(Failure::Validation("body".into())),
    }
}

fn opt_string(b: &Map<String, Value>, k: &str) -> Result<Option<String>, Failure> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Failure::Validation("body".into())),
    }
}

// ── provider calls ──────────────────────────────────────────────────────

/// The row's provider (`router.resolveProvider` by the DB provider field).
async fn provider(state: &AppState, row: &ModelConfigRow) -> Result<Provider, String> {
    let sp = crate::routes::voice::speech::Speech::new(state).map_err(|e| format!("{e:?}"))?;
    crate::routes::voice::reply::provider_for(&sp, row).await
}

/// A row's model for the eval runner: an HTTP provider, or a vendor CLI
/// (no `Provider`; the agent path's `KeyedProvider` runs it).
pub(super) enum Client {
    Api(Box<Provider>),
    Cli(Box<crate::agent_host::KeyedProvider>),
}

/// What [`complete`] runs a request on.
pub(super) trait Complete {
    async fn run(&self, req: &Request) -> Result<Completion, String>;
}

impl Complete for Provider {
    async fn run(&self, req: &Request) -> Result<Completion, String> {
        self.complete(req).await.map_err(|e| e.message)
    }
}

impl Complete for Client {
    async fn run(&self, req: &Request) -> Result<Completion, String> {
        use octipus_agent::ChatModel;
        match self {
            Self::Api(p) => p.complete(req).await,
            Self::Cli(k) => k.complete(req).await,
        }
        .map_err(|e| e.message)
    }
}

/// [`provider`], or the CLI model of a `cli` row.
pub(super) async fn client(state: &Arc<AppState>, row: &ModelConfigRow) -> Result<Client, String> {
    // A plugin model (a lane's) goes the same way: no `Provider` calls it.
    if row.provider == "cli" || row.provider == octipus_models::registry::PLUGIN_PROVIDER {
        return Ok(Client::Cli(Box::new(
            crate::agent_host::KeyedProvider::new(state, row.clone(), Content::unprotected()),
        )));
    }
    provider(state, row).await.map(|p| Client::Api(Box::new(p)))
}

/// One completion, its usage recorded.
async fn complete(
    state: &AppState,
    client: &impl Complete,
    row: &ModelConfigRow,
    req: &Request,
    user: Option<&str>,
    funding: Option<Funding>,
) -> Result<Completion, String> {
    let done = client.run(req).await?;
    if let Ok(db) = state.db() {
        UsageLog {
            db: db.clone(),
            user: user
                .unwrap_or(octipus_models::embed::SYSTEM_USAGE_USER)
                .to_owned(),
            model: row.name.clone(),
            provider: row.provider.clone(),
            by_model_id: false,
            funding,
        }
        .log(&done.usage, &done.model)
        .await;
    }
    Ok(done)
}

/// `{ ...metadata.extraBody, think }`.
fn extra_body(row: &ModelConfigRow, think: bool) -> Map<String, Value> {
    let mut m = row
        .metadata
        .get("extraBody")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    m.insert("think".into(), think.into());
    m
}

fn tool_spec(t: &Value) -> ToolSpec {
    let f = &t["function"];
    ToolSpec {
        name: f["name"].as_str().unwrap_or_default().to_owned(),
        description: f["description"].as_str().unwrap_or_default().to_owned(),
        parameters: f["parameters"].clone(),
        strict: false,
    }
}

/// `String.prototype.slice(0, n)` (UTF-16 units).
fn slice16(s: &str, n: usize) -> &str {
    // A pair cut in half by `n` is left out (JavaScript keeps its lone half).
    let mut units = 0;
    for (at, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..at];
        }
    }
    s
}

// ── POST /conformance/run ───────────────────────────────────────────────

/// `POST /api/evaluations/conformance/run`.
pub(crate) async fn conformance_run(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    raw: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&raw)?;
    let names = opt_strings(&b, "models")?;
    let tests = opt_strings(&b, "tests")?;
    let timeout = match b.get("timeout") {
        None => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(_) => return Err(Failure::Validation("body".into())),
    };
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    if let Some(busy) = already_running(&user.id) {
        return Ok(busy);
    }
    let registry = ModelRegistry::new(state.db()?.clone());
    let mut models = if user.is_admin {
        registry.get_all_models().await?
    } else {
        registry
            .get_models_for_user(&user.id)
            .await?
            .into_iter()
            .filter(|m| m.is_enabled)
            .collect()
    };
    if let Some(names) = names.filter(|n| !n.is_empty()) {
        models.retain(|m| {
            names
                .iter()
                .any(|n| *n == m.name || *n == m.model_id || *n == m.id)
        });
    }
    if models.is_empty() {
        return Ok(bad_request("No enabled models found to test"));
    }
    let job = start("conformance", &user.id, None, None);
    let listed: Vec<String> = models.iter().map(|m| m.name.clone()).collect();
    let (st, uid, id) = (Arc::clone(&state), user.id.clone(), job.clone());
    tokio::spawn(async move {
        let outcome = async {
            let report = conformance::run(&st, &models, tests.as_deref(), timeout, &uid).await;
            let saved = conformance::save(&st, &uid, &report).await?;
            tracing::info!(job_id = %id, user_id = %uid, "Conformance run completed");
            Ok(json!({ "id": saved, "summary": report["summary"], "results": report["results"] }))
        }
        .await;
        if let Err(err) = &outcome {
            tracing::error!(job_id = %id, %err, "Conformance run failed");
        }
        finish(&id, outcome);
    });
    Ok(Reply::ok(
        json!({ "jobId": job, "started": true, "models": listed }),
    ))
}

#[path = "evaluation_conformance.rs"]
mod conformance;

// ── POST /eval/run ──────────────────────────────────────────────────────

const DATASETS_JSON: &str = include_str!("evaluation_datasets.json");

static DATASETS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let mut all: Map<String, Value> = serde_json::from_str(DATASETS_JSON).unwrap_or_default();
    let tools = all.remove("EVAL_TOOLS").unwrap_or_default();
    for set in all.values_mut() {
        for dp in set.as_array_mut().into_iter().flatten() {
            if dp.get("tools").is_some() {
                dp["tools"] = tools.clone();
            }
        }
    }
    all
});

/// `ALL_EVALUATORS` names, in order.
const EVALUATORS: [&str; 8] = [
    "relevance",
    "faithfulness",
    "coherence",
    "format-compliance",
    "latency",
    "tool-accuracy",
    "instruction-following",
    "completeness",
];

/// `POST /api/evaluations/eval/run`.
pub(crate) async fn eval_run(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    raw: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&raw)?;
    let Some(Value::String(model)) = b.get("model") else {
        return Err(Failure::Validation("body".into()));
    };
    let model = model.clone();
    let dataset = opt_string(&b, "dataset")?;
    let wanted = opt_strings(&b, "evaluators")?;
    let name = opt_string(&b, "name")?;
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let registry = ModelRegistry::new(state.db()?.clone());
    if !registry.may_use_install_models(Some(&user.id)).await? {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Evaluations are judged by the install's models, which this account may not use. Ask an admin." }),
        ));
    }
    if let Some(busy) = already_running(&user.id) {
        return Ok(busy);
    }
    let key = dataset.unwrap_or_else(|| "generalQA".into());
    let Some(points) = DATASETS.get(&key).and_then(Value::as_array).cloned() else {
        let names: Vec<&str> = DATASETS.keys().map(String::as_str).collect();
        return Ok(bad_request(&format!(
            "Unknown dataset \"{key}\". Available: {}",
            names.join(", ")
        )));
    };
    let mut evaluators: Vec<&'static str> = EVALUATORS.to_vec();
    if let Some(w) = wanted.filter(|w| !w.is_empty()) {
        evaluators.retain(|e| w.iter().any(|n| n == e));
        if evaluators.is_empty() {
            return Ok(bad_request(&format!(
                "No matching evaluators. Available: {}",
                EVALUATORS.join(", ")
            )));
        }
    }
    let who = Requester {
        user_id: Some(&user.id),
        ..Requester::default()
    };
    let row = resolve_by_name(&registry, &|_| false, who, &user.id, &model).await?;
    if row.is_none() && is_registered_model(&registry, &model, &user.id).await? {
        return Ok(bad_request(&format!("Model '{model}' is not available")));
    }
    let job = start("eval", &user.id, Some(model.clone()), Some(key.clone()));
    let (st, uid, id) = (Arc::clone(&state), user.id.clone(), job.clone());
    let (m, k) = (model.clone(), key.clone());
    tokio::spawn(async move {
        let outcome = evaluation::run(&st, &id, &uid, &m, row, points, &evaluators, name, &k).await;
        match &outcome {
            Ok(_) => tracing::info!(job_id = %id, user_id = %uid, model = %m, "Eval run completed"),
            Err(err) => tracing::error!(job_id = %id, %err, "Eval run failed"),
        }
        finish(&id, outcome);
    });
    Ok(Reply::ok(
        json!({ "jobId": job, "started": true, "model": model, "dataset": key }),
    ))
}

#[path = "evaluation_runner.rs"]
mod evaluation;

/// `GET /status` and the two run POSTs (group `evaluations`).
pub(crate) fn mount() -> Vec<(
    crate::NativeRoute,
    axum::routing::MethodRouter<Arc<AppState>>,
)> {
    use axum::routing::{get, post};
    let r = |method, path| crate::NativeRoute {
        method,
        path,
        group: Some("evaluations"),
    };
    vec![
        (r("GET", "/api/evaluations/status"), get(status)),
        (
            r("POST", "/api/evaluations/conformance/run"),
            post(conformance_run),
        ),
        (r("POST", "/api/evaluations/eval/run"), post(eval_run)),
    ]
}

/// Shared by the two runs: a `ToolCall`'s arguments as an object.
fn args_of(call: &ToolCall) -> Map<String, Value> {
    call.arguments.as_object().cloned().unwrap_or_default()
}

/// A user message with a base64 PNG (`MediaRef` with `data`).
fn with_png(content: &str, png: &str) -> Message {
    let mut m = Message::user(content.to_owned());
    m.media.push(Media {
        kind: MediaKind::Image,
        pages: None,
        mime_type: "image/png".into(),
        path: None,
        data: Some(png.to_owned()),
    });
    m
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The judge's and the tests' unique set helper: first-seen order.
fn unique(items: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.filter(|i| seen.insert(i.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_ids_and_status_follow_node() {
        let id = job_id();
        assert!(id.starts_with("job-"));
        assert_eq!(id.rsplit('-').next().map(str::len), Some(4));
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
    }

    #[test]
    fn datasets_match_node() {
        let names: Vec<&String> = DATASETS.keys().collect();
        assert_eq!(
            names,
            [
                "generalQA",
                "toolCalling",
                "instructionFollowing",
                "codeGeneration"
            ]
        );
        for (name, count) in super::super::DATASETS {
            assert_eq!(
                DATASETS[name].as_array().map(Vec::len),
                Some(count as usize)
            );
        }
        assert_eq!(
            DATASETS["toolCalling"][0]["tools"][0]["function"]["name"],
            "add_numbers"
        );
    }

    #[test]
    fn status_shows_only_the_callers_jobs() {
        let a = start("eval", "user-a", Some("m".into()), Some("generalQA".into()));
        let _b = start("conformance", "user-b", None, None);
        let j = jobs().iter().find(|j| j.id == a).cloned().unwrap();
        let v = j.to_json();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "id",
                "type",
                "userId",
                "startedAt",
                "model",
                "dataset",
                "status"
            ]
        );
        assert!(already_running("user-a").is_some());
        finish(&a, Ok(json!({ "id": "x" })));
        assert!(already_running("user-a").is_none());
        assert!(already_running("user-b").is_some());
        assert_eq!(
            unique(["a", "b", "a"].map(String::from).into_iter()),
            ["a", "b"]
        );
        assert_eq!(slice16("😀x", 1), "");
    }
}

// ── the `/eval` slash command (src/core/commands/eval.ts) ───────────────

/// The command's help table.
fn eval_help() -> String {
    let tests: Vec<&str> = conformance::TESTS.iter().map(|(t, _)| *t).collect();
    format!(
        "**Model Evaluation Commands**\n\n| Sub-command | Description |\n|-------------|-------------|\n\
         | `/eval conformance` | Run conformance tests against all enabled models |\n\
         | `/eval conformance <model>` | Run conformance tests against a specific model |\n\
         | `/eval quality <model>` | Run quality evaluation with generalQA dataset |\n\
         | `/eval compare` | Show cross-model comparison summary from DB |\n\n\
         Available conformance tests: {}",
        tests.join(", ")
    )
}

/// `toFixed(0)` of a ratio as a percentage.
fn pct(x: f64) -> String {
    format!("{:.0}%", (x * 100.0).round())
}

/// `formatConformanceReport`.
fn conformance_table(report: &Value) -> String {
    let results = report["results"].as_array().cloned().unwrap_or_default();
    if results.is_empty() {
        return "_No results. Are any models enabled and their providers available?_".into();
    }
    let tests = unique(
        results
            .iter()
            .map(|r| r["test"].as_str().unwrap_or_default().to_owned()),
    );
    let models = unique(
        results
            .iter()
            .map(|r| r["model"].as_str().unwrap_or_default().to_owned()),
    );
    let short: Vec<String> = tests
        .iter()
        .map(|n| slice16(&n.replace('-', " "), 10).to_owned())
        .collect();
    let mut lines = vec![
        "**Conformance Results**\n".to_owned(),
        format!("| Model | {} |", short.join(" | ")),
        format!("|{}", "----|".repeat(tests.len() + 1)),
    ];
    for m in &models {
        let cells: Vec<&str> = tests
            .iter()
            .map(|t| {
                // Last result wins, as a `Map.set`.
                let hit = results
                    .iter()
                    .rev()
                    .find(|r| r["model"] == *m && r["test"] == *t);
                match hit.and_then(|r| r["status"].as_str()) {
                    None => "—",
                    Some("passed") => "PASS",
                    Some("failed") => "FAIL",
                    Some(_) => "SKIP",
                }
            })
            .collect();
        lines.push(format!("| `{m}` | {} |", cells.join(" | ")));
    }
    let s = &report["summary"];
    lines.push(String::new());
    lines.push(format!(
        "Passed: {} / Failed: {} / Skipped: {} / Duration: {:.1}s",
        s["passed"],
        s["failed"],
        s["skipped"],
        s["durationMs"].as_f64().unwrap_or(0.0) / 1000.0
    ));
    lines.join("\n")
}

/// `formatQualityResults`.
fn quality_table(model: &str, summary: &Value) -> String {
    let Some(entries) = summary.as_object().filter(|m| !m.is_empty()) else {
        return "_No evaluator results produced._".into();
    };
    let mut lines = vec![
        format!("**Quality Evaluation: `{model}`**\n"),
        "| Metric | Score | Pass Rate | Samples |".to_owned(),
        "|--------|-------|-----------|---------|".to_owned(),
    ];
    for (metric, s) in entries {
        let pass = s["passRate"].as_f64().unwrap_or(0.0);
        lines.push(format!(
            "| {metric} | {} | {} ({}) | {} |",
            pct(s["mean"].as_f64().unwrap_or(0.0)),
            pct(pass),
            if pass >= 0.7 { "PASS" } else { "FAIL" },
            s["count"]
        ));
    }
    lines.join("\n")
}

/// `formatCompareSummary` of the per-model aggregate.
fn compare_table(data: &Value) -> String {
    let Some(models) = data.as_object().filter(|m| !m.is_empty()) else {
        return "_No evaluation runs found. Run `/eval quality <model>` first._".into();
    };
    let mut metrics: Vec<String> = models
        .values()
        .filter_map(Value::as_object)
        .flat_map(|m| m.keys().cloned())
        .collect();
    metrics.sort();
    metrics.dedup();
    let short: Vec<&str> = metrics.iter().map(|m| slice16(m, 8)).collect();
    let mut lines = vec![
        "**Cross-Model Comparison** (pass rate per evaluator)\n".to_owned(),
        format!("| Model | {} |", short.join(" | ")),
        format!("|{}", "----|".repeat(metrics.len() + 1)),
    ];
    for (model, per) in models {
        let cells: Vec<String> = metrics
            .iter()
            .map(|m| {
                per.get(m).map_or_else(
                    || "—".to_owned(),
                    |s| pct(s["passRate"].as_f64().unwrap_or(0.0)),
                )
            })
            .collect();
        lines.push(format!("| `{model}` | {} |", cells.join(" | ")));
    }
    lines.join("\n")
}

/// `/eval [conformance [model] | quality <model> | compare]`.
// ponytail: no progress notices ("Running conformance tests against N
// model(s)..."): the command port has no notify; add one with the port.
pub(crate) async fn eval_command(
    state: &Arc<AppState>,
    user: &str,
    is_admin: bool,
    args: &str,
) -> String {
    let mut parts = args.split_whitespace();
    let Some(sub) = parts.next().map(str::to_lowercase) else {
        return eval_help();
    };
    let rest = parts.collect::<Vec<_>>().join(" ");
    let out: Result<String, String> = async {
        let db = state.db().map_err(|e| format!("{e:?}"))?;
        let registry = ModelRegistry::new(db.clone());
        let enabled = async {
            let all = if is_admin {
                registry.get_all_models().await
            } else {
                registry.get_models_for_user(user).await
            }
            .map_err(|e| e.to_string())?;
            Ok::<_, String>(all.into_iter().filter(|m| m.is_enabled).collect::<Vec<_>>())
        };
        let find = |models: Vec<ModelConfigRow>, wanted: &str| {
            let w = wanted.to_lowercase();
            models
                .into_iter()
                .filter(|m| m.model_id == wanted || m.name.to_lowercase() == w)
                .collect::<Vec<_>>()
        };
        match sub.as_str() {
            "conformance" => {
                let mut models = enabled.await?;
                if !rest.is_empty() {
                    models = find(models, &rest);
                    if models.is_empty() {
                        return Ok(format!("No enabled model found matching `{rest}`."));
                    }
                }
                if models.is_empty() {
                    return Ok("No enabled models found. Enable models in the Models page.".into());
                }
                let report = conformance::run(state, &models, None, Some(30_000.0), user).await;
                // Non-fatal, as Node: the report is returned either way.
                let _ = conformance::save(state, user, &report).await;
                Ok(conformance_table(&report))
            }
            "quality" => {
                if rest.is_empty() {
                    return Ok("Usage: `/eval quality <modelId>`\n\nExample: `/eval quality qwen3:14b`".into());
                }
                if !registry.may_use_install_models(Some(user)).await.map_err(|e| e.to_string())? {
                    return Ok("Quality evaluation is judged by the install's models, which this account may not use. Ask an admin.".into());
                }
                let Some(row) = find(enabled.await?, &rest).into_iter().next() else {
                    return Ok(format!("Model `{rest}` not found. Use `/models` to list available models."));
                };
                let points = DATASETS.get("generalQA").and_then(Value::as_array).cloned().unwrap_or_default();
                let evaluators = ["relevance", "coherence", "completeness", "latency"];
                let name = format!("eval-{}-generalQA", row.model_id);
                let model = row.model_id.clone();
                let run = evaluation::run(state, "command", user, &model, Some(row), points, &evaluators, Some(name), "generalQA").await?;
                Ok(quality_table(&model, &run["scores"]))
            }
            "compare" => {
                let texts: Vec<String> = sqlx::query_scalar(
                    "SELECT json_build_object('model', model, 'summary', summary)::text
                     FROM eval_runs WHERE user_id = $1::uuid ORDER BY created_at DESC",
                )
                .bind(user)
                .fetch_all(db)
                .await
                .map_err(|e| e.to_string())?;
                let runs = crate::routes::notes::rows(&texts).map_err(|e| format!("{e:?}"))?;
                Ok(compare_table(&super::aggregate(&runs)))
            }
            other => Ok(format!("Unknown sub-command: `{other}`\n\n{}", eval_help())),
        }
    }
    .await;
    out.unwrap_or_else(|e| format!("Evaluation failed: {e}"))
}

#[cfg(test)]
mod eval_command_tests {
    use serde_json::json;

    #[test]
    fn tables_follow_node() {
        let data = json!({ "m": { "relevance": { "mean": 0.5, "passRate": 0.75, "count": 4 } } });
        assert_eq!(
            super::compare_table(&data),
            "**Cross-Model Comparison** (pass rate per evaluator)\n\n| Model | relevanc |\n|----|----|\n| `m` | 75% |"
        );
        assert_eq!(
            super::quality_table("m", &data["m"]),
            "**Quality Evaluation: `m`**\n\n| Metric | Score | Pass Rate | Samples |\n|--------|-------|-----------|---------|\n| relevance | 50% | 75% (PASS) | 4 |"
        );
    }
}
