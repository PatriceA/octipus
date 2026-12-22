//! `POST /api/eval/run` and `GET /api/eval/status` (src/api/routes/eval.ts):
//! one operator eval run at a time, its output kept for `/status`.
//!
//! Node spawned `npx tsx src/eval/cli.ts` (or `src/eval/red-team/cli.ts`).
//! No Node runs here (D14): the run is this binary's `eval` subcommand
//! ([`cli::main`]), `octipus eval [--suite S] [--model M]` / `octipus eval
//! red-team [--model M]`, with the same argv guard. The subcommand runs the
//! suites in unit mode (classifier only, no provider calls) and the
//! model-free decision sets; it refuses red-team with exit 2, and `/status`
//! reports each exit code with the output.

#[path = "eval_runs/cli.rs"]
pub mod cli;
#[path = "eval_runs/compare.rs"]
mod compare;
#[path = "eval_runs/decisions.rs"]
mod decisions;
#[path = "eval_runs/gate.rs"]
mod gate;
#[path = "eval_runs/suites.rs"]
mod suites;
#[cfg(test)]
#[path = "eval_runs/tests_integration.rs"]
mod tests_integration;
#[cfg(test)]
#[path = "eval_runs/tests_pg.rs"]
mod tests_pg;
#[cfg(test)]
#[path = "eval_runs/tests_workspace.rs"]
mod tests_workspace;
#[path = "eval_runs/workspace.rs"]
mod workspace;

use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use octipus_models::js;
use octipus_models::registry::ModelRegistry;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::{denied, error};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

/// A run: Node's `EvalRun` without the process handle.
#[derive(Debug, Clone)]
struct Run {
    id: String,
    started: DateTime<Utc>,
    suite: Option<String>,
    kind: String,
    /// The last 200 output chunks.
    output: Vec<String>,
    exit_code: Option<i32>,
}

#[derive(Debug, Default)]
struct Runs {
    running: Option<Run>,
    last: Option<Run>,
}

static RUNS: LazyLock<Mutex<Runs>> = LazyLock::new(Mutex::default);

fn runs() -> MutexGuard<'static, Runs> {
    RUNS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `ARGV_SAFE`: a suite name or model id, never something argv reads as an option.
fn argv_safe(v: &str) -> bool {
    let mut b = v.bytes();
    b.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && b.all(|c| c.is_ascii_alphanumeric() || b"._:/-".contains(&c))
}

fn reject(label: &str, v: Option<&str>) -> Option<String> {
    v.filter(|v| !argv_safe(v)).map(|_| {
        format!(
            "Invalid {label}: use letters, digits and . _ : / - only, and do not start with \"-\"."
        )
    })
}

/// `buildEvalRunArgv`: the subcommand's arguments, or the refusal.
fn build_argv(
    red_team: bool,
    suite: Option<&str>,
    model: Option<&str>,
) -> Result<Vec<String>, String> {
    if let Some(e) = reject("suite", suite).or_else(|| reject("model", model)) {
        return Err(e);
    }
    let mut args = vec!["eval".to_owned()];
    if red_team {
        args.push("red-team".into());
    } else if let Some(s) = suite.filter(|s| !s.is_empty()) {
        args.extend(["--suite".into(), s.to_owned()]);
    }
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        args.extend(["--model".into(), m.to_owned()]);
    }
    Ok(args)
}

/// A destructured body field as the route uses it: a string, a number or
/// boolean as its JavaScript text, anything falsy or structured absent.
// ponytail: an object or array field is dropped (Node would stringify it
// into the argv check, which refuses it anyway).
fn field(b: &Value, k: &str) -> Option<String> {
    match b.get(k)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(js::number_to_string(n.as_f64().unwrap_or(f64::NAN))),
        Value::Bool(true) => Some("true".into()),
        _ => None,
    }
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `output.join('').slice(-4000)` (UTF-16 units).
fn tail(output: &[String]) -> String {
    let all = output.concat();
    let len = js::utf16_len(&all);
    let mut cut = js::utf16_to_byte(&all, len.saturating_sub(4000)).min(all.len());
    while !all.is_char_boundary(cut) {
        cut += 1;
    }
    all[cut..].to_owned()
}

/// The model check: a personal model is refused, and with no model some
/// install model must exist.
async fn model_refusal(state: &AppState, model: Option<&str>) -> Result<Option<Reply>, Failure> {
    let registry = ModelRegistry::new(state.db()?.clone());
    // An operator's run never spends a user's personal key.
    if let Some(m) = model {
        if registry.is_personal_model_name(m).await? {
            return Ok(Some(error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "Model '{m}' is a personal model; evaluation runs use install models only"
                ),
            )));
        }
    } else {
        let default = registry.get_default_model().await.ok().flatten();
        if default.is_none_or(|d| d.model_id.is_empty())
            && registry
                .get_all_models()
                .await
                .unwrap_or_default()
                .is_empty()
        {
            return Ok(Some(error(
                StatusCode::BAD_REQUEST,
                "No model selected and no enabled models configured. Register a model (and set one as default), or pass `model` in the request body.",
            )));
        }
    }
    Ok(None)
}

/// `POST /api/eval/run`.
pub(crate) async fn run(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    raw: Bytes,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    // Starting a run spends model calls with the server's keys: operators only.
    if !user.is_admin {
        return Ok(error(StatusCode::FORBIDDEN, "Admin access required"));
    }
    // `const { … } = body`: an absent body throws (500).
    if raw.is_empty() {
        return Err(Failure::internal("Cannot destructure an undefined body"));
    }
    let b: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    let suite = field(&b, "suite");
    let model = field(&b, "model");
    // `type = 'eval'` defaults only an undefined value.
    let kind = match b.get("type") {
        None => "eval".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => js::stringify(v),
    };
    if let Some(r) = &runs().running {
        return Ok(Reply::ok(json!({
            "error": format!("An eval is already running (started {})", iso(r.started)),
            "running": true,
        })));
    }
    if let Some(refused) = model_refusal(&state, model.as_deref()).await? {
        return Ok(refused);
    }
    let args = match build_argv(kind == "red-team", suite.as_deref(), model.as_deref()) {
        Ok(a) => a,
        Err(e) => return Ok(error(StatusCode::BAD_REQUEST, &e)),
    };
    let exe = std::env::current_exe().map_err(|e| Failure::internal(e.to_string()))?;
    let cwd = std::env::current_dir().map_err(|e| Failure::internal(e.to_string()))?;
    let id = format!("run-{}", Utc::now().timestamp_millis());
    let mut child = Command::new(exe)
        .args(&args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Failure::internal(format!("eval run could not start: {e}")))?;
    {
        let mut r = runs();
        // Another request may have started one while this one checked models.
        if r.running.is_some() {
            let _ = child.start_kill();
            let started = r.running.as_ref().map_or_else(Utc::now, |x| x.started);
            return Ok(Reply::ok(json!({
                "error": format!("An eval is already running (started {})", iso(started)),
                "running": true,
            })));
        }
        r.running = Some(Run {
            id: id.clone(),
            started: Utc::now(),
            suite: suite.clone(),
            kind: kind.clone(),
            output: vec![],
            exit_code: None,
        });
    }
    let readers = [
        child.stdout.take().map(|s| tokio::spawn(collect(s))),
        child.stderr.take().map(|s| tokio::spawn(collect(s))),
    ];
    tokio::spawn(async move {
        let code = child.wait().await.ok().and_then(|s| s.code());
        for r in readers.into_iter().flatten() {
            let _ = r.await;
        }
        let mut r = runs();
        if let Some(mut done) = r.running.take() {
            done.exit_code = code;
            r.last = Some(done);
        }
    });
    Ok(Reply::ok(json!({
        "runId": id, "started": true, "type": kind, "suite": suite.as_deref().unwrap_or("all"),
    })))
}

/// Appends a pipe's chunks to the running run's output (last 200 kept).
async fn collect(mut pipe: impl AsyncRead + Unpin) {
    let mut buf = vec![0u8; 8192];
    // ponytail: a multi-byte character split across two reads becomes two
    // replacement characters (Node's streaming TextDecoder joins them).
    while let Ok(n) = pipe.read(&mut buf).await {
        if n == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
        if let Some(run) = runs().running.as_mut() {
            run.output.push(text);
            if run.output.len() > 200 {
                run.output.remove(0);
            }
        }
    }
}

/// `GET /api/eval/status`.
pub(crate) async fn status(Extension(p): Extension<Principal>) -> Reply {
    if let Some(reply) = denied(&p) {
        return reply;
    }
    let r = runs();
    if let Some(run) = &r.running {
        return Reply::ok(json!({
            "running": true, "runId": run.id, "type": run.kind,
            "suite": run.suite.as_deref().unwrap_or("all"), "startedAt": iso(run.started),
            "elapsedMs": (Utc::now() - run.started).num_milliseconds(),
            "output": tail(&run.output),
        }));
    }
    match &r.last {
        Some(run) => Reply::ok(json!({
            "running": false,
            "lastRun": {
                "runId": run.id, "type": run.kind, "suite": run.suite.as_deref().unwrap_or("all"),
                "exitCode": run.exit_code, "output": tail(&run.output),
            },
        })),
        None => Reply::ok(json!({ "running": false })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_follows_build_eval_run_argv() {
        assert_eq!(
            build_argv(false, Some("core"), Some("gpt-4o")).unwrap(),
            ["eval", "--suite", "core", "--model", "gpt-4o"]
        );
        assert_eq!(
            build_argv(true, Some("core"), None).unwrap(),
            ["eval", "red-team"]
        );
        assert_eq!(build_argv(false, None, None).unwrap(), ["eval"]);
        assert_eq!(
            build_argv(false, Some("--evalDir"), None).unwrap_err(),
            "Invalid suite: use letters, digits and . _ : / - only, and do not start with \"-\"."
        );
        assert!(
            build_argv(false, None, Some("a b"))
                .unwrap_err()
                .starts_with("Invalid model")
        );
        assert!(argv_safe("openai/gpt-4o:latest") && !argv_safe("") && !argv_safe("-x"));
    }

    #[test]
    fn fields_and_output_tail() {
        let b = json!({ "suite": "", "model": 5, "type": null });
        assert_eq!(field(&b, "suite"), None);
        assert_eq!(field(&b, "model").as_deref(), Some("5"));
        let long = vec!["x".repeat(3000), "y".repeat(3000)];
        let t = tail(&long);
        assert_eq!(t.len(), 4000);
        assert!(t.starts_with('x') && t.ends_with('y'));
    }
}
