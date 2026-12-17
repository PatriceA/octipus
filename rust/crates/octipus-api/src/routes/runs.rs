//! `/api/runs/{sessionId}` (src/api/routes/runs.ts): a run's `run_events`
//! stream (`readRunEvents`, src/core/run-log.ts) and that stream folded into
//! spans with `cost_log` attributed by time window (`buildTrace`,
//! src/core/run-trace.ts).
//!
//! Ownership is the scoped session lookup (`ScopedSessionRepo.findById`):
//! the caller's own chat session, any owner's for an admin by id, never a
//! room or a session in a shared workspace; otherwise 404. Reads only, no Node
//! cache (consistency audit: NATIVE-SAFE).
//!
//! `limit` is a `TypeBox` `t.Number()` query field ([`query_number`]); a
//! positive fraction or one past `bigint` reaches Postgres, which refuses it,
//! and the route answers 500 with Drizzle's `Failed query` text.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use octipus_models::js;
use serde_json::{Map, Value, json};
// Every dynamic SQL string below interpolates only the constants of this module.
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::rows;
use super::notifications::query_map;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace};

/// One `run_events` row as Drizzle returns it (schema order).
const EVENT_JSON: &str = r#"json_build_object(
    'seq', e.seq, 'runId', e.run_id, 'subject', e.subject, 'subjectId', e.subject_id,
    'parentSubjectId', e.parent_subject_id, 'event', e.event, 'payload', e.payload,
    'createdAt', to_char(e.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// `createdAt` as `Date.getTime()` (truncated to the millisecond).
const EPOCH_MS: &str = "(extract(epoch FROM date_trunc('milliseconds', {c})) * 1000)::bigint";

/// Subjects the events route's query schema accepts.
const SUBJECTS: [&str; 4] = ["swarm_node", "pipeline_node", "plan_item", "tool"];

/// `TRACE_EVENT_CAP`: the newest slice a trace folds.
const TRACE_EVENT_CAP: i64 = 5000;

/// The message `personalScope` throws for a space principal.
const SPACE_PRINCIPAL: &str =
    "Personal repositories reached with a space principal; use contentRepos(principal)";

/// `TypeBox` `Value.Convert` then `Check` of a `t.Number()` query field
/// (`IsStringNumeric` takes `parseFloat`); `None` is the 422.
fn query_number(v: &str) -> Option<f64> {
    let t = js::trim(v);
    let n = match js::string_to_number(v) {
        Some(_) if t.is_empty() => None,
        // `parseFloat` stops at the radix letter.
        Some(_) if matches!(t.get(..2), Some("0x" | "0X" | "0o" | "0O" | "0b" | "0B")) => Some(0.0),
        n => n,
    };
    n.or_else(|| match v.to_lowercase().as_str() {
        "true" => Some(1.0),
        "false" => Some(0.0),
        _ => None,
    })
    .filter(|n| n.is_finite())
}

/// The `Failed query` message of `readRunEvents` with a positive `limit`
/// Postgres refuses (a fraction or past `bigint`); `None` when it runs.
fn failed_events(run: &str, subject: Option<&str>, limit: f64) -> Option<String> {
    #[allow(clippy::cast_precision_loss)]
    let refused = limit > 0.0 && (limit.fract() != 0.0 || limit >= i64::MAX as f64);
    if !refused {
        return None;
    }
    let (filter, params) = match subject {
        Some(s) => (
            "(\"run_events\".\"run_id\" = $1 and \"run_events\".\"subject\" = $2)",
            format!("{run},{s}"),
        ),
        None => ("\"run_events\".\"run_id\" = $1", run.to_owned()),
    };
    let n = if subject.is_some() { 3 } else { 2 };
    Some(format!(
        "Failed query: select \"seq\", \"run_id\", \"subject\", \"subject_id\", \"parent_subject_id\", \"event\", \"payload\", \"created_at\" from \"run_events\" where {filter} order by \"run_events\".\"seq\" desc limit ${n}\nparams: {params},{}",
        js::number_to_string(limit)
    ))
}

/// `ScopedSessionRepo.findById` reduced to existence. `Err` is the reply of a
/// request Node refuses.
pub(crate) async fn owns_run(
    db: &PgPool,
    principal: &Principal,
    id: &str,
) -> Result<Result<bool, Reply>, Failure> {
    let ws = match &principal.workspace {
        Some(Workspace::Shared { .. }) => {
            return Ok(Err(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": SPACE_PRINCIPAL }),
            )));
        }
        Some(Workspace::Personal { id }) => Some(id.as_str()),
        None => None,
    };
    if !is_uuid(id) {
        return Ok(Ok(false));
    }
    // An admin's by-id read skips the owner filter, never the workspace rule.
    let owner = principal
        .user
        .as_ref()
        .filter(|u| !u.is_admin)
        .map(|u| u.id.as_str());
    let found: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM sessions s
         WHERE s.id = $1::uuid AND ($2::uuid IS NULL OR s.user_id = $2::uuid)
           AND ($3::uuid IS NULL OR s.workspace_id = $3::uuid OR s.workspace_id IS NULL)
           AND (s.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = s.workspace_id AND pw.kind = 'personal'))
           AND s.kind = 'chat'
         LIMIT 1",
    )
    .bind(id)
    .bind(owner)
    .bind(ws)
    .fetch_optional(db)
    .await?;
    Ok(Ok(found.is_some()))
}

/// The run's events in `seq` order with their millisecond timestamps;
/// `limit > 0` keeps the newest `limit` (`readRunEvents`).
async fn read_events(
    db: &PgPool,
    run: &str,
    subject: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<(String, f64)>, Failure> {
    let ms = EPOCH_MS.replace("{c}", "e.created_at");
    let filter = "e.run_id = $1::uuid AND ($2::text IS NULL OR e.subject = $2::run_event_subject)";
    let sql = match limit.filter(|l| *l > 0) {
        Some(_) => format!(
            "SELECT * FROM (SELECT {EVENT_JSON} AS j, {ms} AS ms, e.seq FROM run_events e WHERE {filter}
             ORDER BY e.seq DESC LIMIT $3) t ORDER BY t.seq"
        ),
        None => format!(
            "SELECT {EVENT_JSON} AS j, {ms} AS ms, e.seq FROM run_events e WHERE {filter} ORDER BY e.seq
             LIMIT $3"
        ),
    };
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(run)
        .bind(subject)
        .bind(limit.filter(|l| *l > 0))
        .fetch_all(db)
        .await?;
    // Millisecond epochs of real timestamps are exact in an f64.
    #[allow(clippy::cast_precision_loss)]
    Ok(rows.into_iter().map(|(j, ms, _)| (j, ms as f64)).collect())
}

pub(crate) fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

pub(crate) fn session_not_found() -> Reply {
    Reply::status(
        StatusCode::NOT_FOUND,
        json!({ "error": "Session not found" }),
    )
}

/// `GET /api/runs/{sessionId}/events?subject&limit`.
pub(crate) async fn events(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(session_id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let subject = q.get("subject").map(String::as_str);
    if subject.is_some_and(|s| !SUBJECTS.contains(&s)) {
        return Err(Failure::Validation("query".into()));
    }
    let limit = match q.get("limit") {
        Some(l) => Some(query_number(l).ok_or_else(|| Failure::Validation("query".into()))?),
        None => None,
    };
    if !principal.is_authenticated() {
        return Ok(unauthenticated());
    }
    let db = state.db()?;
    match owns_run(db, &principal, &session_id).await? {
        Err(reply) => return Ok(reply),
        Ok(false) => return Ok(session_not_found()),
        Ok(true) => {}
    }
    if let Some(error) = limit.and_then(|l| failed_events(&session_id, subject, l)) {
        return Ok(Reply::status(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": error }),
        ));
    }
    // Integral and inside `bigint` here; `readRunEvents` ignores the rest.
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit.filter(|l| *l > 0.0).map(|l| l as i64);
    let texts: Vec<String> = read_events(db, &session_id, subject, limit)
        .await?
        .into_iter()
        .map(|(j, _)| j)
        .collect();
    Ok(Reply::ok(
        json!({ "runId": session_id, "events": rows(&texts)? }),
    ))
}

/// `GET /api/runs/{sessionId}/trace`.
pub(crate) async fn trace(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(session_id): Path<String>,
) -> Result<Reply, Failure> {
    if !principal.is_authenticated() {
        return Ok(unauthenticated());
    }
    let db = state.db()?;
    match owns_run(db, &principal, &session_id).await? {
        Err(reply) => return Ok(reply),
        Ok(false) => return Ok(session_not_found()),
        Ok(true) => {}
    }
    let raw = read_events(db, &session_id, None, Some(TRACE_EVENT_CAP)).await?;
    let mut events = Vec::with_capacity(raw.len());
    for (text, ms) in &raw {
        let row: Value = serde_json::from_str::<Value>(text)
            .map(js::normalize)
            .map_err(|e| Failure::internal(e.to_string()))?;
        events.push(TraceEvent::from_row(&row, *ms));
    }
    // `since`: the first event's `Date`, else the epoch.
    #[allow(clippy::cast_possible_truncation)]
    let since = events.first().map_or(0, |e| e.at as i64);
    let ms = EPOCH_MS.replace("{c}", "c.created_at");
    let costs: Vec<(i64, i32, i32, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ms}, c.input_tokens, c.output_tokens, c.total_cost::text FROM cost_log c
         WHERE c.session_id = $1::uuid AND c.created_at >= timestamptz 'epoch' + $2 * interval '1 millisecond'
         ORDER BY c.created_at"
    )))
    .bind(&session_id)
    .bind(since)
    .fetch_all(db)
    .await?;
    #[allow(clippy::cast_precision_loss)]
    let costs: Vec<Cost> = costs
        .into_iter()
        .map(|(at, i, o, total)| Cost {
            at: at as f64,
            tokens: f64::from(i) + f64::from(o),
            // float4 text is the shortest form, the digits Node parses.
            total: total.parse().unwrap_or(f64::NAN),
        })
        .collect();
    let mut body = build_trace(&session_id, &events, &costs);
    #[allow(clippy::cast_possible_wrap)]
    let truncated = raw.len() as i64 == TRACE_EVENT_CAP;
    if let Value::Object(o) = &mut body {
        o.insert("truncated".into(), Value::Bool(truncated));
    }
    Ok(Reply::ok(body))
}

/// The fields of a `run_events` row `buildTrace` reads.
struct TraceEvent {
    subject: String,
    subject_id: String,
    event: String,
    /// `e.payload ?? {}`.
    payload: Value,
    at: f64,
}

impl TraceEvent {
    fn from_row(row: &Value, at: f64) -> Self {
        let s = |k: &str| {
            row.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let payload = match row.get("payload") {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(p) => p.clone(),
        };
        Self {
            subject: s("subject"),
            subject_id: s("subjectId"),
            event: s("event"),
            payload,
            at,
        }
    }

    fn field(&self, k: &str) -> Option<&Value> {
        self.payload.as_object().and_then(|o| o.get(k))
    }
}

struct Cost {
    at: f64,
    tokens: f64,
    total: f64,
}

struct Span {
    id: String,
    subject: String,
    subject_id: String,
    name: String,
    start: f64,
    end: Option<f64>,
    /// A tool call's supplied duration, kept as given: `end - start` over
    /// epoch milliseconds would round a fractional one.
    duration: Option<f64>,
    status: &'static str,
    open: bool,
    cost: f64,
    tokens: f64,
    calls: u32,
    detail: Value,
}

impl Span {
    fn into_json(self) -> Value {
        let num = |v: Option<f64>| v.map_or(Value::Null, js::number);
        json!({
            "id": self.id,
            "subject": self.subject,
            "subjectId": self.subject_id,
            "name": self.name,
            "startMs": js::number(self.start),
            "endMs": num(self.end),
            "durationMs": num(self.duration.or(self.end.map(|e| e - self.start))),
            "status": self.status,
            "open": self.open,
            "costUsd": js::number(self.cost),
            "tokens": js::number(self.tokens),
            "modelCalls": self.calls,
            "detail": js::normalize(self.detail),
        })
    }
}

/// `{ ...v }`: own enumerable properties of a JSON value as an object
/// (strings spread into their characters, arrays into their indices).
// ponytail: JavaScript spreads a string by UTF-16 code unit; astral characters
// spread as one entry here. Run log payloads are objects.
fn spread(v: &Value) -> Map<String, Value> {
    match v {
        Value::Object(o) => o.clone(),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, x)| (i.to_string(), x.clone()))
            .collect(),
        Value::String(s) => s
            .chars()
            .enumerate()
            .map(|(i, c)| (i.to_string(), Value::String(c.to_string())))
            .collect(),
        _ => Map::new(),
    }
}

/// `str(v, fallback)`: a non-empty string, else the fallback.
fn non_empty<'a>(v: Option<&'a Value>, fallback: &'a str) -> &'a str {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
}

/// `buildTrace` (src/core/run-trace.ts), over events already in `seq` order.
fn build_trace(run: &str, events: &[TraceEvent], costs: &[Cost]) -> Value {
    let mut spans: Vec<Span> = Vec::new();
    // Open span index per subject key, and visits per key.
    let mut open: HashMap<String, usize> = HashMap::new();
    let mut visits: HashMap<String, u32> = HashMap::new();
    for e in events {
        let key = format!("{}:{}", e.subject, e.subject_id);
        match e.event.as_str() {
            "tool_call" => {
                let duration = e.field("durationMs").and_then(Value::as_f64).unwrap_or(0.0);
                let ok = e.field("status").and_then(Value::as_str) == Some("success");
                spans.push(Span {
                    id: format!("tool:{}#{}", e.subject_id, spans.len()),
                    subject: "tool".into(),
                    subject_id: e.subject_id.clone(),
                    name: e.subject_id.clone(),
                    start: e.at - duration,
                    end: Some(e.at),
                    duration: Some(duration),
                    status: if ok { "completed" } else { "failed" },
                    open: false,
                    cost: 0.0,
                    tokens: 0.0,
                    calls: 0,
                    detail: e.payload.clone(),
                });
            }
            "node_entered" | "spawn" | "item_started" => {
                let visit = visits.get(&key).copied().unwrap_or(0) + 1;
                visits.insert(key.clone(), visit);
                if let Some(prev) = open.get(&key).and_then(|&i| spans.get_mut(i)) {
                    prev.end = Some(e.at);
                    prev.status = "failed";
                    prev.open = false;
                }
                let name = non_empty(e.field("name"), non_empty(e.field("title"), &e.subject_id));
                open.insert(key.clone(), spans.len());
                spans.push(Span {
                    id: format!("{key}#{visit}"),
                    subject: e.subject.clone(),
                    subject_id: e.subject_id.clone(),
                    name: name.to_owned(),
                    start: e.at,
                    end: None,
                    duration: None,
                    status: "running",
                    open: true,
                    cost: 0.0,
                    tokens: 0.0,
                    calls: 0,
                    detail: e.payload.clone(),
                });
            }
            "node_completed" | "node_failed" | "result" | "cancel" | "item_finished" => {
                let Some(span) = open.remove(&key).and_then(|i| spans.get_mut(i)) else {
                    continue;
                };
                span.end = Some(e.at);
                span.status = if matches!(e.event.as_str(), "node_failed" | "cancel") {
                    "failed"
                } else {
                    "completed"
                };
                span.open = false;
                let mut merged = spread(&span.detail);
                merged.extend(spread(&e.payload));
                span.detail = Value::Object(merged);
            }
            _ => {}
        }
    }

    let (total_cost, total_tokens, unattributed) = attribute_costs(&mut spans, costs);

    let start = spans.iter().map(|s| s.start).reduce(f64::min);
    let end = spans
        .iter()
        .map(|s| s.end.unwrap_or(s.start))
        .reduce(f64::max);
    let num = |v: Option<f64>| v.map_or(Value::Null, js::number);
    let count = |subject: &str| spans.iter().filter(|s| s.subject == subject).count();
    let totals = json!({
        "costUsd": js::number(total_cost),
        "tokens": js::number(total_tokens),
        "modelCalls": costs.len(),
        "unattributedCostUsd": js::number(unattributed),
        "nodes": count("pipeline_node"),
        "toolCalls": count("tool"),
    });
    let spans: Vec<Value> = spans.into_iter().map(Span::into_json).collect();
    json!({
        "runId": run,
        "startMs": num(start),
        "endMs": num(end),
        "durationMs": num(start.zip(end).map(|(s, e)| e - s)),
        "spans": spans,
        "totals": totals,
    })
}

/// Cost rows onto spans: the innermost containing non-tool span wins (the
/// latest start; the first such span on a tie, as the stable sort does).
/// Returns the total cost, the total tokens and the cost outside every span.
fn attribute_costs(spans: &mut [Span], costs: &[Cost]) -> (f64, f64, f64) {
    let (mut unattributed, mut total_cost, mut total_tokens) = (0.0, 0.0, 0.0);
    for c in costs {
        total_cost += c.total;
        total_tokens += c.tokens;
        let mut innermost: Option<usize> = None;
        for (i, s) in spans.iter().enumerate() {
            let contains =
                s.subject != "tool" && s.start <= c.at && s.end.is_none_or(|end| end >= c.at);
            if contains && innermost.is_none_or(|j| s.start > spans[j].start) {
                innermost = Some(i);
            }
        }
        match innermost {
            Some(i) => {
                let s = &mut spans[i];
                s.cost += c.total;
                s.tokens += c.tokens;
                s.calls += 1;
            }
            None => unattributed += c.total,
        }
    }

    (total_cost, total_tokens, unattributed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq_subject: &str, id: &str, event: &str, payload: Value, at: f64) -> TraceEvent {
        TraceEvent {
            subject: seq_subject.into(),
            subject_id: id.into(),
            event: event.into(),
            payload: if payload.is_null() {
                json!({})
            } else {
                payload
            },
            at,
        }
    }

    #[test]
    fn limit_is_typebox_number_and_postgres_bigint() {
        for (raw, want) in [
            ("5", Some(5.0)),
            (" 1.5 ", Some(1.5)),
            ("1e3", Some(1000.0)),
            ("0x10", Some(0.0)),
            ("TRUE", Some(1.0)),
            ("false", Some(0.0)),
            ("", None),
            ("abc", None),
            ("Infinity", None),
            ("1e400", None),
        ] {
            assert_eq!(query_number(raw), want, "{raw}");
        }
        assert_eq!(failed_events("r", None, 3.0), None);
        assert_eq!(failed_events("r", None, -1.5), None);
        // The recorded Node answer (conformance 43-history-native).
        assert_eq!(
            failed_events("r", None, 1.5).unwrap(),
            "Failed query: select \"seq\", \"run_id\", \"subject\", \"subject_id\", \"parent_subject_id\", \"event\", \"payload\", \"created_at\" from \"run_events\" where \"run_events\".\"run_id\" = $1 order by \"run_events\".\"seq\" desc limit $2\nparams: r,1.5"
        );
        assert!(
            failed_events("r", Some("tool"), 1e21).unwrap().ends_with(
                "$2) order by \"run_events\".\"seq\" desc limit $3\nparams: r,tool,1e+21"
            )
        );
    }

    /// The seeded run of the `history-native` scenario, Node's answer.
    #[test]
    fn trace_matches_node() {
        let t = 4_070_908_800_000.0;
        let events = vec![
            ev(
                "pipeline_node",
                "n1",
                "node_entered",
                json!({"10": "x", "a": 1, "name": "Plan"}),
                t,
            ),
            ev(
                "tool",
                "fs.read",
                "tool_call",
                json!({"status": "success", "durationMs": 250}),
                t + 1234.0,
            ),
            ev(
                "pipeline_node",
                "n1",
                "node_completed",
                json!({"a": 2, "out": "ok"}),
                t + 2000.0,
            ),
            ev(
                "pipeline_node",
                "n1",
                "node_entered",
                json!({"name": "", "title": "Again"}),
                t + 3000.0,
            ),
            ev(
                "pipeline_node",
                "n1",
                "node_entered",
                Value::Null,
                t + 4000.0,
            ),
            ev(
                "swarm_node",
                "c1",
                "spawn",
                json!({"role": "coder"}),
                t + 4500.0,
            ),
            ev("swarm_node", "c1", "cancel", json!([1, 2]), t + 5000.0),
            ev("plan_item", "p1", "item_started", json!("text"), t + 5500.0),
            ev(
                "plan_item",
                "p1",
                "item_finished",
                json!({"status": "done"}),
                t + 6000.0,
            ),
            ev(
                "tool",
                "shell.exec",
                "tool_call",
                json!({"status": "error", "durationMs": 12.5}),
                t + 6500.0,
            ),
            ev("tool", "web.fetch", "tool_call", Value::Null, t + 6600.0),
            ev(
                "pipeline_node",
                "n2",
                "node_failed",
                json!({"error": "x"}),
                t + 7000.0,
            ),
            ev("swarm_node", "c2", "result", json!({}), t + 7200.0),
        ];
        let cost = |at: f64, tokens: f64, total: f64| Cost {
            at: t + at,
            tokens,
            total,
        };
        let costs = vec![
            cost(500.0, 15.0, 0.25),
            cost(1000.0, 3.0, 0.000_015),
            cost(2500.0, 7.0, 0.1),
            cost(4700.0, 7.0, 0.2),
            cost(100_000.0, 9.0, 0.3),
        ];
        let got = build_trace("r", &events, &costs);
        let want: Value = serde_json::from_str(r#"{"runId":"r","startMs":4070908800000,"endMs":4070908806600,"durationMs":6600,"spans":[
          {"id":"pipeline_node:n1#1","subject":"pipeline_node","subjectId":"n1","name":"Plan","startMs":4070908800000,"endMs":4070908802000,"durationMs":2000,"status":"completed","open":false,"costUsd":0.250015,"tokens":18,"modelCalls":2,"detail":{"10":"x","a":2,"name":"Plan","out":"ok"}},
          {"id":"tool:fs.read#1","subject":"tool","subjectId":"fs.read","name":"fs.read","startMs":4070908800984,"endMs":4070908801234,"durationMs":250,"status":"completed","open":false,"costUsd":0,"tokens":0,"modelCalls":0,"detail":{"status":"success","durationMs":250}},
          {"id":"pipeline_node:n1#2","subject":"pipeline_node","subjectId":"n1","name":"Again","startMs":4070908803000,"endMs":4070908804000,"durationMs":1000,"status":"failed","open":false,"costUsd":0,"tokens":0,"modelCalls":0,"detail":{"name":"","title":"Again"}},
          {"id":"pipeline_node:n1#3","subject":"pipeline_node","subjectId":"n1","name":"n1","startMs":4070908804000,"endMs":null,"durationMs":null,"status":"running","open":true,"costUsd":0.3,"tokens":9,"modelCalls":1,"detail":{}},
          {"id":"swarm_node:c1#1","subject":"swarm_node","subjectId":"c1","name":"c1","startMs":4070908804500,"endMs":4070908805000,"durationMs":500,"status":"failed","open":false,"costUsd":0.2,"tokens":7,"modelCalls":1,"detail":{"0":1,"1":2,"role":"coder"}},
          {"id":"plan_item:p1#1","subject":"plan_item","subjectId":"p1","name":"p1","startMs":4070908805500,"endMs":4070908806000,"durationMs":500,"status":"completed","open":false,"costUsd":0,"tokens":0,"modelCalls":0,"detail":{"0":"t","1":"e","2":"x","3":"t","status":"done"}},
          {"id":"tool:shell.exec#6","subject":"tool","subjectId":"shell.exec","name":"shell.exec","startMs":4070908806487.5,"endMs":4070908806500,"durationMs":12.5,"status":"failed","open":false,"costUsd":0,"tokens":0,"modelCalls":0,"detail":{"status":"error","durationMs":12.5}},
          {"id":"tool:web.fetch#7","subject":"tool","subjectId":"web.fetch","name":"web.fetch","startMs":4070908806600,"endMs":4070908806600,"durationMs":0,"status":"failed","open":false,"costUsd":0,"tokens":0,"modelCalls":0,"detail":{}}],
          "totals":{"costUsd":0.850015,"tokens":41,"modelCalls":5,"unattributedCostUsd":0.1,"nodes":3,"toolCalls":3}}"#).unwrap();
        assert_eq!(js::stringify(&got), js::stringify(&js::normalize(want)));
    }
}

#[cfg(test)]
mod qa_tests {
    use super::*;
    use std::time::Instant;

    fn event(subject: &str, id: &str, name: &str, at: f64, payload: Value) -> TraceEvent {
        TraceEvent {
            subject: subject.into(),
            subject_id: id.into(),
            event: name.into(),
            payload,
            at,
        }
    }

    #[test]
    fn qa_empty_trace_keeps_unattributed_cost_without_inventing_times() {
        let got = build_trace(
            "empty",
            &[],
            &[Cost {
                at: 1.0,
                tokens: 3.0,
                total: 0.5,
            }],
        );
        assert_eq!(got["spans"], json!([]));
        for key in ["startMs", "endMs", "durationMs"] {
            assert_eq!(got[key], Value::Null);
        }
        assert_eq!(
            got["totals"],
            json!({
                "costUsd": 0.5, "tokens": 3, "modelCalls": 1,
                "unattributedCostUsd": 0.5, "nodes": 0, "toolCalls": 0
            })
        );
    }

    #[test]
    fn qa_cost_boundaries_ties_and_tool_exclusion() {
        let events = [
            event("pipeline_node", "outer", "node_entered", 10.0, json!({})),
            event("swarm_node", "first", "spawn", 20.0, json!({})),
            event("swarm_node", "tie", "spawn", 20.0, json!({})),
            event(
                "tool",
                "tool",
                "tool_call",
                30.0,
                json!({"durationMs": 20, "status": "success"}),
            ),
            event("swarm_node", "first", "result", 30.0, json!({})),
            event("swarm_node", "tie", "result", 30.0, json!({})),
            event("pipeline_node", "outer", "node_completed", 40.0, json!({})),
        ];
        let costs: Vec<Cost> = [9.0, 10.0, 20.0, 30.0, 40.0, 41.0]
            .into_iter()
            .map(|at| Cost {
                at,
                tokens: 1.0,
                total: 0.5,
            })
            .collect();
        let got = build_trace("boundary", &events, &costs);
        let spans = got["spans"].as_array().unwrap();
        assert_eq!(spans[0]["modelCalls"], 2);
        assert_eq!(spans[1]["modelCalls"], 2);
        assert_eq!(spans[2]["modelCalls"], 0);
        assert_eq!(spans[3]["modelCalls"], 0);
        assert_eq!(got["totals"]["unattributedCostUsd"], 1.0);
        assert_eq!(got["totals"]["tokens"], 6.0);
        assert_eq!(got["totals"]["costUsd"], 3.0);
    }

    #[test]
    fn qa_invalid_tool_duration_and_unmatched_close_do_not_invent_spans() {
        for duration in [Value::Null, json!("3"), json!(true), json!([]), json!({})] {
            let got = build_trace(
                "invalid",
                &[
                    event("pipeline_node", "missing", "node_failed", 1.0, json!({})),
                    event(
                        "tool",
                        "read",
                        "tool_call",
                        20.0,
                        json!({"durationMs": duration, "status": "success"}),
                    ),
                ],
                &[],
            );
            assert_eq!(got["spans"].as_array().unwrap().len(), 1);
            assert_eq!(got["spans"][0]["startMs"], 20.0);
            assert_eq!(got["spans"][0]["durationMs"], 0.0);
            assert_eq!(got["spans"][0]["status"], "completed");
        }
    }

    /// Node reports the supplied duration as is; recomputing it from the
    /// epoch-millisecond start and end rounds 12.345 to 12.34521484375.
    #[test]
    fn tool_duration_keeps_fractional_value() {
        let at = 4_070_908_800_000.0;
        let got = build_trace(
            "frac",
            &[event(
                "tool",
                "read",
                "tool_call",
                at,
                json!({"durationMs": 12.345, "status": "success"}),
            )],
            &[],
        );
        assert_eq!(got["spans"][0]["durationMs"], 12.345);
        assert_eq!(got["spans"][0]["startMs"], at - 12.345);
        assert_eq!(got["spans"][0]["endMs"], at);
    }

    #[test]
    fn qa_subject_keys_separate_same_id_and_revisit_closes_only_its_subject() {
        let got = build_trace(
            "subjects",
            &[
                event("pipeline_node", "same", "node_entered", 1.0, json!({})),
                event("swarm_node", "same", "spawn", 2.0, json!({})),
                event("pipeline_node", "same", "node_entered", 3.0, json!({})),
                event("swarm_node", "same", "cancel", 4.0, json!({})),
            ],
            &[Cost {
                at: 100.0,
                tokens: 2.0,
                total: 0.25,
            }],
        );
        let spans = got["spans"].as_array().unwrap();
        assert_eq!(spans[0]["endMs"], 3.0);
        assert_eq!(spans[0]["status"], "failed");
        assert_eq!(spans[1]["endMs"], 4.0);
        assert_eq!(spans[1]["status"], "failed");
        assert_eq!(spans[2]["id"], "pipeline_node:same#2");
        assert_eq!(spans[2]["open"], true);
        assert_eq!(spans[2]["modelCalls"], 1);
        assert_eq!(got["endMs"], 4.0);
    }

    #[test]
    fn qa_trace_cap_benchmark_checks_results_without_timing_threshold() {
        let events: Vec<TraceEvent> = (0..5000)
            .map(|i| {
                event(
                    "pipeline_node",
                    &i.to_string(),
                    "node_entered",
                    f64::from(i),
                    json!({}),
                )
            })
            .collect();
        let costs: Vec<Cost> = (0..100)
            .map(|i| Cost {
                at: f64::from(i * 50),
                tokens: 1.0,
                total: 0.5,
            })
            .collect();
        let start = Instant::now();
        let got = build_trace("benchmark", &events, &costs);
        eprintln!("5000 trace events, 100 costs: {:?}", start.elapsed());
        assert_eq!(got["spans"].as_array().unwrap().len(), 5000);
        assert_eq!(got["totals"]["modelCalls"], 100);
        assert_eq!(got["totals"]["costUsd"], 50.0);
        assert_eq!(got["totals"]["unattributedCostUsd"], 0.0);
        assert_eq!(got["totals"]["nodes"], 5000);
    }
}
