//! The `eval/run` background job: model outputs for a dataset, the eight
//! evaluators (src/models/evaluation/evaluators.ts), `runEvaluation`
//! (runner.ts) and `saveEvalRunWithDataset`.

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use chrono::{SecondsFormat, Utc};
use futures_util::future::{BoxFuture, join_all};
use futures_util::{FutureExt, StreamExt};
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::{Funding, Message, Request, js};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::{args_of, client, complete, elapsed_ms, extra_body, slice16, tool_spec};
use crate::AppState;

fn iso_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Fills the outputs, runs the evaluators, saves the run: the job's result.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    state: &Arc<AppState>,
    job: &str,
    user: &str,
    model: &str,
    row: Option<ModelConfigRow>,
    points: Vec<Value>,
    evaluators: &[&'static str],
    name: Option<String>,
    dataset: &str,
) -> Result<Value, String> {
    let provider_name = row
        .as_ref()
        .map_or("unknown", |r| r.provider.as_str())
        .to_owned();
    let model_id = row
        .as_ref()
        .map_or(model, |r| r.model_id.as_str())
        .to_owned();
    // A raw id with no row has no provider here (Node's name heuristic):
    // each point then carries the error, as a failed completion does.
    let client = match &row {
        Some(r) => client(state, r).await,
        None => Err(format!("No provider for model \"{model}\"")),
    };
    let mut stamped = Vec::with_capacity(points.len());
    for mut dp in points {
        let mut latency: Option<u64> = None;
        if dp["output"].as_str().is_none_or(str::is_empty) {
            let mut messages = vec![];
            if let Some(sys) = dp["systemPrompt"].as_str().filter(|s| !s.is_empty()) {
                messages.push(Message::system(sys.to_owned()));
            }
            messages.push(Message::user(
                dp["input"].as_str().unwrap_or_default().to_owned(),
            ));
            let req = Request {
                model: model_id.clone(),
                messages,
                tools: dp["tools"]
                    .as_array()
                    .map(|t| t.iter().map(tool_spec).collect())
                    .unwrap_or_default(),
                temperature: Some(0.3),
                max_tokens: Some(1024),
                extra_body: row.as_ref().map_or_else(
                    || {
                        let mut m = Map::new();
                        m.insert("think".into(), true.into());
                        m
                    },
                    |r| extra_body(r, true),
                ),
                user_id: Some(user.to_owned()),
                ..Request::default()
            };
            let start = Instant::now();
            let done = match (&client, &row) {
                (Ok(c), Some(r)) => complete(state, c, r, &req, Some(user), None).await,
                (Err(e), _) => Err(e.clone()),
                (Ok(_), None) => Err("no row".into()),
            };
            match done {
                Ok(c) => {
                    latency = Some(elapsed_ms(start));
                    dp["output"] = json!(c.content);
                    if let Some(tc) = c.tool_calls.first() {
                        dp["actualToolCall"] = json!({ "name": tc.name, "args": args_of(tc) });
                    }
                }
                Err(err) => {
                    tracing::error!(job_id = job, user_id = user, model = %model_id,
                        datapoint_input = slice16(dp["input"].as_str().unwrap_or_default(), 120),
                        %err, "Eval datapoint completion failed");
                    dp["output"] = json!(format!("[Error: {err}]"));
                }
            }
        }
        dp["model"] = json!(model);
        dp["provider"] = json!(provider_name);
        if let Some(ms) = latency {
            dp["latencyMs"] = json!(ms);
        }
        stamped.push(dp);
    }
    let run = run_evaluation(state, &stamped, evaluators, name).await;
    let row: String = sqlx::query_scalar(
        "INSERT INTO eval_runs (user_id, name, model, dataset_name, evaluators, results, summary)
         VALUES ($1::uuid, $2, $3, $4, $5::jsonb, $6::jsonb, $7::jsonb)
         RETURNING json_build_object('id', id, 'name', name, 'model', model, 'datasetName', dataset_name,
           'summary', summary, 'createdAt',
           to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text",
    )
    .bind(user)
    .bind(run["name"].as_str())
    .bind(run["model"].as_str())
    .bind(dataset)
    .bind(run["evaluators"].to_string())
    .bind(run["results"].to_string())
    .bind(run["summary"].to_string())
    .fetch_one(state.db().map_err(|e| e.to_string())?)
    .await
    .map_err(|e| e.to_string())?;
    let saved: Value = serde_json::from_str(&row).map_err(|e| e.to_string())?;
    Ok(json!({
        "id": saved["id"], "name": saved["name"], "model": saved["model"],
        "datasetName": saved["datasetName"], "scores": saved["summary"],
        "results": run["results"], "createdAt": saved["createdAt"],
    }))
}

/// One evaluator's score.
fn score(metric: &str, score: f64, status: &str, reasoning: impl Into<String>) -> Value {
    json!({ "metric": metric, "score": js::number(score), "status": status, "reasoning": reasoning.into() })
}

/// `scoreStatus`.
fn pass_fail(s: f64) -> &'static str {
    if s >= 0.7 { "PASS" } else { "FAIL" }
}

/// `runEvaluation(dataset, evaluators, { name, concurrency: 3 })`.
async fn run_evaluation(
    state: &Arc<AppState>,
    dataset: &[Value],
    evaluators: &[&'static str],
    name: Option<String>,
) -> Value {
    let mut results = vec![];
    // Batches of 5 points, all of a batch at once; up to 3 evaluators of a
    // point at once, scores in the order they finish.
    for batch in dataset.chunks(5) {
        let points: Vec<BoxFuture<'_, Value>> = batch
            .iter()
            .map(|dp| point(state, dp, evaluators).boxed())
            .collect();
        results.extend(join_all(points).await);
    }
    let mut summary = Map::new();
    for e in evaluators {
        let applicable: Vec<&Value> = results
            .iter()
            .filter_map(|r| r["scores"].as_array()?.iter().find(|s| s["metric"] == *e))
            .filter(|s| s["status"] != "UNKNOWN")
            .collect();
        if applicable.is_empty() {
            continue;
        }
        #[allow(clippy::cast_precision_loss)]
        let n = applicable.len() as f64;
        let mean = applicable
            .iter()
            .map(|s| s["score"].as_f64().unwrap_or(f64::NAN))
            .sum::<f64>()
            / n;
        #[allow(clippy::cast_precision_loss)]
        let passed = applicable.iter().filter(|s| s["status"] == "PASS").count() as f64;
        summary.insert(
            (*e).to_owned(),
            json!({ "mean": js::number(super::super::round3(mean)), "passRate": js::number(super::super::round3(passed / n)), "count": applicable.len() }),
        );
    }
    let model = dataset
        .first()
        .and_then(|d| d["model"].as_str())
        .unwrap_or("unknown")
        .to_owned();
    let name = name.unwrap_or_else(|| format!("eval-{model}-{}", &iso_now()[..19]));
    json!({
        "id": uuid::Uuid::new_v4().to_string(), "name": name, "model": model,
        "evaluators": evaluators, "results": results, "summary": summary, "createdAt": iso_now(),
    })
}

/// One point's result: up to 3 evaluators at once, scores in the order
/// they finish.
async fn point(state: &Arc<AppState>, dp: &Value, evaluators: &[&'static str]) -> Value {
    let runs: Vec<BoxFuture<'_, Value>> = evaluators
        .iter()
        .map(|e| evaluate(state, e, dp).boxed())
        .collect();
    let scores: Vec<Value> = futures_util::stream::iter(runs)
        .buffer_unordered(3)
        .collect()
        .await;
    let mut r = Map::new();
    r.insert("dataPointId".into(), dp["id"].clone());
    r.insert("input".into(), dp["input"].clone());
    r.insert("output".into(), dp["output"].clone());
    if let Some(reference) = dp.get("reference") {
        r.insert("reference".into(), reference.clone());
    }
    r.insert("scores".into(), Value::Array(scores));
    r.insert("timestamp".into(), json!(iso_now()));
    Value::Object(r)
}

/// `defineEvaluator(...).evaluate(dp)`; a thrown evaluator is `UNKNOWN`.
async fn evaluate(state: &Arc<AppState>, e: &str, dp: &Value) -> Value {
    let output = dp["output"].as_str().unwrap_or_default();
    if output.is_empty() || output.starts_with("[Error") {
        return score(e, 0.0, "FAIL", "No model output");
    }
    let input = dp["input"].as_str().unwrap_or_default();
    let judged = |prompt: String| async move {
        let (s, reasoning) = judge(state, &prompt).await;
        let n = s / 10.0;
        score(e, n, pass_fail(n), reasoning)
    };
    match e {
        "relevance" => {
            judged(format!("Question: {input}\n\nResponse: {output}\n\nRate 0-10 how relevant this response is to the question.")).await
        }
        "faithfulness" => match dp["context"].as_array().filter(|c| !c.is_empty()) {
            None => score(e, -1.0, "UNKNOWN", "No context provided to evaluate faithfulness"),
            Some(ctx) => {
                let joined: Vec<&str> = ctx.iter().map(|c| c.as_str().unwrap_or_default()).collect();
                judged(format!(
                    "Context:\n{}\n\nQuestion: {input}\n\nResponse: {output}\n\nGiven this context, rate 0-10 if the response is grounded in the provided information.",
                    joined.join("\n---\n")
                ))
                .await
            }
        },
        "coherence" => {
            judged(format!("Response: {output}\n\nRate 0-10 the coherence and logical structure of this response.")).await
        }
        "format-compliance" => format_compliance(dp["reference"].as_str(), output),
        "latency" => latency(dp["latencyMs"].as_f64()),
        "tool-accuracy" => tool_accuracy(dp.get("expectedToolCall"), dp.get("actualToolCall")),
        "instruction-following" => {
            let sys = dp["systemPrompt"].as_str().filter(|s| !s.is_empty());
            let constraints: Vec<&str> = dp["constraints"]
                .as_array()
                .map(|c| c.iter().map(|v| v.as_str().unwrap_or_default()).collect())
                .unwrap_or_default();
            if sys.is_none() && constraints.is_empty() {
                return score(e, -1.0, "UNKNOWN", "No system prompt or constraints to evaluate against");
            }
            let mut parts = vec![];
            if let Some(s) = sys {
                parts.push(format!("The system prompt said: {s}"));
            }
            if !constraints.is_empty() {
                parts.push(format!("The constraints were: {}", constraints.join(", ")));
            }
            judged(format!(
                "{}\n\nUser question: {input}\n\nResponse: {output}\n\nRate 0-10 how well the response follows these instructions.",
                parts.join("\n")
            ))
            .await
        }
        "completeness" => {
            judged(format!("Question: {input}\n\nResponse: {output}\n\nRate 0-10 how completely this response addresses all parts of the question. Does it answer everything asked, or is it partial/lazy?")).await
        }
        _ => score(e, 0.0, "UNKNOWN", "Evaluator error: unknown evaluator"),
    }
}

static BULLETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^(\s*[-*•]\s|\s*\d+[.)]\s)").unwrap_or_else(|_| unreachable!())
});

fn format_compliance(reference: Option<&str>, output: &str) -> Value {
    let e = "format-compliance";
    let Some(reference) = reference.filter(|r| !r.is_empty()) else {
        return score(e, 1.0, "PASS", "No format expectation defined");
    };
    let r = js::trim(reference);
    if (r.starts_with('{') && r.ends_with('}')) || (r.starts_with('[') && r.ends_with(']')) {
        return if serde_json::from_str::<Value>(js::trim(output)).is_ok() {
            score(e, 1.0, "PASS", "Output is valid JSON")
        } else {
            score(e, 0.0, "FAIL", "Expected JSON but output is not valid JSON")
        };
    }
    if BULLETS.is_match(r) {
        return if BULLETS.is_match(js::trim(output)) {
            score(e, 1.0, "PASS", "Output has bullet structure")
        } else {
            score(
                e,
                0.3,
                "FAIL",
                "Expected bullet structure but output lacks bullets",
            )
        };
    }
    score(
        e,
        1.0,
        "PASS",
        "No specific format requirement detected in reference",
    )
}

fn latency(ms: Option<f64>) -> Value {
    let e = "latency";
    let Some(ms) = ms else {
        return score(e, 0.5, "UNKNOWN", "No latency data available");
    };
    let t = js::number_to_string(ms);
    if ms < 3_000.0 {
        score(e, 1.0, "PASS", format!("{t}ms < 3s — excellent"))
    } else if ms <= 10_000.0 {
        score(e, 0.7, "PASS", format!("{t}ms between 3-10s — acceptable"))
    } else if ms <= 30_000.0 {
        score(e, 0.4, "FAIL", format!("{t}ms between 10-30s — slow"))
    } else {
        score(e, 0.0, "FAIL", format!("{t}ms > 30s — too slow"))
    }
}

fn tool_accuracy(expected: Option<&Value>, actual: Option<&Value>) -> Value {
    let e = "tool-accuracy";
    let Some(expected) = expected else {
        return score(e, 0.5, "UNKNOWN", "No expected tool call defined");
    };
    let Some(actual) = actual else {
        return score(e, 0.0, "FAIL", "Expected a tool call but none was made");
    };
    let mut s = 0.0;
    let mut reasons: Vec<String> = vec![];
    let (en, an) = (&expected["name"], &actual["name"]);
    if en == an {
        s += 0.3;
        reasons.push("correct tool name".into());
    } else {
        reasons.push(format!(
            "wrong tool: expected \"{}\", got \"{}\"",
            en.as_str().unwrap_or_default(),
            an.as_str().unwrap_or_default()
        ));
    }
    let empty = Map::new();
    let ea = expected["args"].as_object().unwrap_or(&empty);
    let aa = actual["args"].as_object().unwrap_or(&empty);
    let mut keys: Vec<&String> = ea.keys().collect();
    keys.sort();
    #[allow(clippy::cast_precision_loss)]
    let total = keys.len() as f64;
    if keys.is_empty() {
        s += 0.3;
        reasons.push("no expected args to check".into());
        s += 0.4;
        reasons.push("no expected arg values to check".into());
    } else {
        let matching = keys.iter().filter(|k| aa.contains_key(**k)).count();
        #[allow(clippy::cast_precision_loss)]
        let key_score = matching as f64 / total;
        s += 0.3 * key_score;
        reasons.push(if matching == keys.len() {
            "all argument keys present".into()
        } else {
            format!("{matching}/{} argument keys match", keys.len())
        });
        let values = keys
            .iter()
            .filter(|k| {
                aa.get(**k)
                    .is_some_and(|v| js::stringify(v) == js::stringify(&ea[**k]))
            })
            .count();
        #[allow(clippy::cast_precision_loss)]
        let val_score = values as f64 / total;
        s += 0.4 * val_score;
        reasons.push(if values == keys.len() {
            "all argument values correct".into()
        } else {
            format!("{values}/{} argument values correct", keys.len())
        });
    }
    score(e, s, pass_fail(s), reasons.join("; "))
}

static THINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<think>.*?</think>").unwrap_or_else(|_| unreachable!()));
static SCORE_JSON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)\{.*?"score"\s*:\s*(\d+(?:\.\d+)?).*?\}"#).unwrap_or_else(|_| unreachable!())
});
static BARE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(\d+(?:\.\d+)?)\b").unwrap_or_else(|_| unreachable!()));

const JUDGE_SYSTEM: &str = "You are an evaluation judge. Rate the following on a scale of 0-10. Respond with ONLY a JSON object: {\"score\": N, \"reasoning\": \"brief explanation\"}";

/// `Math.min(10, Math.max(0, Number(x)))`.
fn clamp10(v: &Value) -> f64 {
    let n = match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => js::string_to_number(s).unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        _ => f64::NAN,
    };
    if n.is_nan() { n } else { n.clamp(0.0, 10.0) }
}

/// `llmJudge(prompt)`: `(score 0-10, reasoning)`.
async fn judge(state: &Arc<AppState>, prompt: &str) -> (f64, String) {
    let Ok(db) = state.db() else {
        return (0.5, "No model configured for evaluation".into());
    };
    let registry = ModelRegistry::new(db.clone());
    let row = match registry.get_model_for_topic("background").await {
        Ok(Some(r)) => Some(r),
        _ => registry.get_default_model().await.ok().flatten(),
    };
    let Some(row) = row else {
        return (0.5, "No model configured for evaluation".into());
    };
    let messages = vec![
        Message::system(JUDGE_SYSTEM),
        Message::user(prompt.to_owned()),
    ];
    let req = |max: u32, think: bool| Request {
        model: row.model_id.clone(),
        messages: messages.clone(),
        temperature: Some(0.1),
        max_tokens: Some(max),
        extra_body: extra_body(&row, think),
        ..Request::default()
    };
    let call = async {
        let llm = client(state, &row).await?;
        let first = complete(
            state,
            &llm,
            &row,
            &req(1024, true),
            None,
            Some(Funding::Install),
        )
        .await?;
        if js::trim(&first.content).is_empty() {
            return complete(
                state,
                &llm,
                &row,
                &req(256, false),
                None,
                Some(Funding::Install),
            )
            .await;
        }
        Ok(first)
    };
    let content = match call.await {
        Ok(c) => c.content,
        Err(err) => return (0.0, format!("Evaluator error: {}", slice16(&err, 200))),
    };
    parse_judgement(&content)
}

/// The judge's reply as a score: a `{"score": N}` object, else a bare number.
fn parse_judgement(content: &str) -> (f64, String) {
    let text = THINK.replace_all(js::trim(content), "");
    let text = js::trim(&text);
    if let Some(m) = SCORE_JSON.find(text)
        && let Ok(parsed) = serde_json::from_str::<Value>(m.as_str())
    {
        let reasoning = match &parsed["reasoning"] {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            other => js::stringify(other),
        };
        return (clamp10(&parsed["score"]), reasoning);
    }
    if let Some(c) = BARE.captures(text) {
        let n = c[1].parse::<f64>().unwrap_or(f64::NAN).clamp(0.0, 10.0);
        return (n, slice16(text, 200).to_owned());
    }
    let shown = slice16(text, 200);
    (
        0.0,
        format!(
            "Could not parse score from: {}",
            if shown.is_empty() {
                "(empty response)"
            } else {
                shown
            }
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programmatic_evaluators_match_node() {
        let t = tool_accuracy(
            Some(&json!({ "name": "add_numbers", "args": { "a": 5, "b": 3 } })),
            Some(&json!({ "name": "add_numbers", "args": { "a": 5.0, "b": "3" } })),
        );
        assert_eq!(
            t["reasoning"],
            "correct tool name; all argument keys present; 1/2 argument values correct"
        );
        assert_eq!(t["score"].as_f64(), Some(0.3 + 0.3 * 1.0 + 0.4 * 0.5));
        assert_eq!(t["status"], "PASS");
        assert_eq!(tool_accuracy(None, None)["status"], "UNKNOWN");
        assert_eq!(
            latency(Some(2500.0))["reasoning"],
            "2500ms < 3s — excellent"
        );
        assert_eq!(latency(None)["score"], 0.5);
        assert_eq!(
            format_compliance(Some("- a\n- b"), "1. x")["status"],
            "PASS"
        );
        assert_eq!(format_compliance(Some("- a"), "plain")["score"], 0.3);
        assert_eq!(
            format_compliance(Some("[1]"), " [2] ")["reasoning"],
            "Output is valid JSON"
        );
    }

    #[test]
    fn judge_replies_parse_like_node() {
        assert_eq!(
            parse_judgement("<think>7</think> {\"score\": 8, \"reasoning\": \"ok\"}"),
            (8.0, "ok".into())
        );
        assert!((parse_judgement("I give it 12 out of 10").0 - 10.0).abs() < f64::EPSILON);
        assert_eq!(
            parse_judgement("  "),
            (0.0, "Could not parse score from: (empty response)".into())
        );
    }
}
