//! The pipeline tools of the root agent (src/core/agent/meta-tools.ts,
//! pipeline-tools.ts, src/core/swarm/lanes-tool.ts): `create_pipeline`,
//! `invoke_recipe`, `list_recipes`, `list_pipeline_templates`,
//! `get_pipeline_status`, `resume_pipeline`, `answer_pipeline_approval`,
//! `update_pipeline_items`, `stop_pipeline` and `list_lanes`. Each runs what
//! the REST routes run, as the calling user, after checking that the pipeline
//! belongs to the caller's user, session and workspace.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use axum::Extension;
use axum::extract::{Path as AxPath, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue};
use octipus_agent::handoff::strip_pipeline_control_blocks as strip;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::resolve::{Requester, resolve_by_topic};
use octipus_models::workspace::{ResolveError, Slot, workspace_setting, workspace_settings};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::pipeline::Principal;
use crate::routes::pipelines::{self, CreateBody, NodeBody};
use crate::routes::sessions::idempotent;
use crate::skill_tools::{agent, principal, reply, text};
use crate::swarm_host::Caller;

/// The tool names served here.
pub(crate) const TOOLS: &[&str] = &[
    "create_pipeline",
    "invoke_recipe",
    "list_recipes",
    "list_pipeline_templates",
    "get_pipeline_status",
    "resume_pipeline",
    "answer_pipeline_approval",
    "update_pipeline_items",
    "stop_pipeline",
    "list_lanes",
];

const ONCE: &str = "A pipeline has already been created for this request. Summarize its verified status for the user. Use get_pipeline_status to monitor this handle, or resume_pipeline to recover a failed run.";
const STATUS_TIMEOUT: Duration = Duration::from_secs(15);

/// Agents that created a pipeline: `pipelineCreated`, once per turn.
// ponytail: keyed by the root agent id (one per turn), emptied past 4096
// entries; a turn-boundary hook would drop each entry exactly.
static CREATED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

enum Gate {
    Check,
    Set,
    Clear,
}

/// Clears the one-shot gate of its turn on drop.
struct Release(Option<String>);

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            gate(t, &Gate::Clear);
        }
    }
}

fn gate(key: &str, op: &Gate) -> bool {
    let mut g = CREATED.lock().unwrap_or_else(PoisonError::into_inner);
    match op {
        Gate::Check => g.contains(key),
        Gate::Set => {
            if g.len() > 4096 {
                g.clear();
            }
            g.insert(key.to_owned())
        }
        Gate::Clear => g.remove(key),
    }
}

fn js_str(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// A pipeline of this user, session and workspace.
async fn own(c: &Caller, args: &Value) -> Result<Value, String> {
    let id = text(args, "id").ok_or("id must be a pipeline handle")?;
    let row: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM pipelines p WHERE p.id::text = $1 AND p.user_id::text = $2
           AND p.session_id::text = $3 AND p.workspace_id::text IS NOT DISTINCT FROM $4",
        pipelines::pipeline_json()
    )))
    .bind(&id)
    .bind(&c.user_id)
    .bind(&c.session_id)
    .bind(c.workspace_id.as_deref())
    .fetch_optional(&c.db)
    .await
    .map_err(|e| e.to_string())?;
    row.and_then(|r| serde_json::from_str(&r).ok())
        .ok_or_else(|| "Pipeline not found in this session".into())
}

/// `listRecipes` / `listAvailableTemplates`, one line each.
fn template_lines(templates: &[Value], recipes: bool) -> String {
    templates
        .iter()
        .map(|t| {
            let desc = t["description"]
                .as_str()
                .filter(|d| !d.is_empty())
                .unwrap_or("No description");
            let stages = t["steps"].as_array().map_or(0, Vec::len);
            let preset = if t["isPreset"] == true {
                " (preset)"
            } else {
                ""
            };
            let name = js_str(&t["name"]);
            if !recipes {
                return format!("- **{name}**{preset}: {desc} ({stages} stages)");
            }
            let params = t["parameters"]
                .as_array()
                .filter(|p| !p.is_empty())
                .map_or_else(
                    || "none".to_owned(),
                    |p| {
                        p.iter()
                            .map(|p| {
                                let star = if p["requirement"] == "required" {
                                    "*"
                                } else {
                                    ""
                                };
                                format!("{}:{}{star}", js_str(&p["key"]), js_str(&p["inputType"]))
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    },
                );
            format!("- **{name}**{preset}: {desc} ({stages} stages; params: {params})")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn templates(state: &Arc<AppState>, p: &Principal) -> Result<Vec<Value>, String> {
    let body = reply(pipelines::templates(State(state.clone()), Extension(p.clone())).await)?;
    Ok(body["templates"].as_array().cloned().unwrap_or_default())
}

/// `create_pipeline` / `invoke_recipe` (`createPipelineOnce`).
#[allow(clippy::too_many_lines)] // one port of createPipelineOnce and its gates
async fn create(
    c: &Caller,
    state: &Arc<AppState>,
    args: &Value,
    recipe: bool,
) -> Result<String, String> {
    let p = principal(c).await;
    let args = if recipe {
        let title = args
            .get("title")
            .filter(|t| t.as_str().is_some_and(|s| !s.is_empty()))
            .or_else(|| args.get("recipeName"));
        json!({ "title": title, "templateName": args.get("recipeName"),
                "description": args.get("description"), "params": args.get("params") })
    } else {
        args.clone()
    };
    // No live agent: no turn to key the gate on, so none (it would outlive the turn).
    let turn = agent(c, state).map(|a| a.id);
    let key = text(&args, "clientRequestId")
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty());
    if turn.as_deref().is_some_and(|t| gate(t, &Gate::Check)) {
        return Err(ONCE.into());
    }
    let wanted = js_str(&args["templateName"]);
    let all = templates(state, &p).await?;
    let Some(matched) = all.iter().find(|t| {
        t["name"]
            .as_str()
            .is_some_and(|n| n.to_lowercase() == wanted.to_lowercase())
            || t["id"] == wanted.as_str()
    }) else {
        let names: Vec<&str> = all.iter().filter_map(|t| t["name"].as_str()).collect();
        return Ok(format!(
            "Template \"{wanted}\" not found. Available templates: {}. {}",
            if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            },
            if names.is_empty() {
                "No templates exist. Use spawn_child for any delegation needs, or ask the user to create a pipeline template."
            } else {
                "Use one of the listed templates, or use spawn_child for simpler tasks."
            }
        ));
    };
    let name = js_str(&matched["name"]);
    let number = |k: &str| args.get(k).and_then(Value::as_f64);
    let attended = !nobody_answers(c, state).await?;
    let build = || CreateBody {
        template: name.clone(),
        description: js_str(&args["description"]),
        title: text(&args, "title"),
        session: Some(c.session_id.clone()).filter(|s| !s.is_empty()),
        max_retries: number("maxRetries"),
        // The prompt waits as long as a forwarded approval does.
        approval_timeout: Some(3_600_000.0),
        params: args
            .get("params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        permission_profile: args
            .get("permissionProfile")
            .filter(|v| !v.is_null())
            .cloned(),
        max_parallel_items: number("maxParallelItems"),
        attended,
    };
    // Released on drop unless the pipeline started: any `?` below lets the model retry.
    let mut release = Release(turn.clone());
    if let Some(t) = &turn {
        gate(t, &Gate::Set);
    }
    let start =
        || async { crate::routes::spaces::done(pipelines::create_run(state, &p, build()).await) };
    let (status, body, replayed) = if let Some(key) = &key {
        let mut headers = HeaderMap::new();
        headers.insert(
            "idempotency-key",
            HeaderValue::from_str(key).map_err(|e| e.to_string())?,
        );
        let print = json!([
            name,
            args.get("title"),
            args.get("description"),
            args.get("params")
        ]);
        let res = idempotent::run(
            &c.db,
            &headers,
            &c.user_id,
            "tool.create_pipeline",
            &print,
            start,
        )
        .await
        .map_err(|e| format!("{e:?}"))?;
        let replayed = res.headers().contains_key("idempotent-replayed");
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        (
            status,
            serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            replayed,
        )
    } else {
        let r = start().await.map_err(|e| format!("{e:?}"))?;
        (
            if r.body().get("pipelineId").is_some() {
                202
            } else {
                400
            },
            r.body().clone(),
            false,
        )
    };
    if status < 300 && body.get("pipelineId").is_some() {
        release.0 = None;
        let id = js_str(&body["pipelineId"]);
        if !replayed {
            return Ok(json!({ "id": id, "status": "running", "message": "Pipeline started. Use get_pipeline_status to monitor or collect_children to await its outcome; do not claim completion until it finishes." }).to_string());
        }
        let current: Option<String> =
            sqlx::query_scalar("SELECT status::text FROM pipelines WHERE id::text = $1")
                .bind(&id)
                .fetch_optional(&c.db)
                .await
                .unwrap_or(None);
        return Ok(json!({ "id": id, "status": current.unwrap_or_else(|| "running".into()), "replayed": true,
            "message": format!("Pipeline {id} was already created for this clientRequestId; it was not started again. Use get_pipeline_status to monitor it.") }).to_string());
    }
    // Not created: `release` frees the gate so the model can retry with fixed input.
    let key = key.unwrap_or_default();
    match body["code"].as_str() {
        Some("idempotency_key_reused") => Ok(format!(
            "clientRequestId \"{key}\" was already used for a different create_pipeline request. Use a new clientRequestId for new work."
        )),
        Some("idempotency_in_progress") => Ok(format!(
            "A create_pipeline call with clientRequestId \"{key}\" is still starting. Do not create another; check list/get_pipeline_status shortly."
        )),
        _ => {
            let why = js_str(&body["error"]);
            tracing::error!(template = %name, %why, "create_pipeline failed to start the pipeline");
            Ok(format!("Pipeline could not start: {why}"))
        }
    }
}

// ── get_pipeline_status ──────────────────────────────────────────────────

fn int(args: &Value, key: &str) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation)] // a page size or a cursor
    args.get(key)
        .and_then(Value::as_f64)
        .map(|n| n.floor() as i64)
}

fn when(v: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    v.as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
}

/// `pipelineDenialHistory`.
fn denial_history(meta: &Value) -> Value {
    let records = meta["deniedRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let dated: Vec<(&Value, _)> = records
        .iter()
        .filter_map(|r| when(&r["at"]).map(|d| (r, d)))
        .collect();
    let repair = when(&meta["policyRepair"]["resolvedAt"]);
    json!({
        "total": records.len(),
        "recordedCallGrantCount": meta["approvedCalls"].as_array().map_or(0, Vec::len),
        "lastDeniedAt": dated.iter().max_by_key(|(_, d)| *d).map(|(r, _)| r["at"].clone()),
        "lastRecordedRepairAt": repair.map(|_| meta["policyRepair"]["resolvedAt"].clone()),
        "denialsSinceRecordedRepair": repair.map(|r| dated.iter().filter(|(_, d)| *d > r).count()),
        "undatedDenialCount": records.len() - dated.len(),
        "note": "Historical dispatch outcomes, not current permission checks. Check the current summary, coordinator request, repair record and effective grants before retrying or requesting consent.",
    })
}

/// `pipelineSummary`: live state before a summary an earlier transition left.
fn summary(pipeline: &Value, nodes: &[Value], items: &[Value]) -> String {
    let node = nodes
        .iter()
        .find(|n| n["nodeKey"] == pipeline["currentNodeKey"]);
    let item = items.iter().find(|i| i["status"] == "running");
    let at = node
        .map(|n| format!(" at \"{}\"", js_str(&n["name"])))
        .unwrap_or_default();
    let item_for = item
        .map(|i| format!(" for \"{}\"", js_str(&i["title"])))
        .unwrap_or_default();
    let place = format!("{at}{item_for}");
    match pipeline["status"].as_str().unwrap_or_default() {
        "running" => format!("Running{place}."),
        "awaiting_approval" => {
            let pending = &pipeline["metadata"]["pendingApproval"];
            let stage = pending["stage"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map_or(place, |s| format!(" at \"{s}\""));
            let subject = pending["subject"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| format!(": {s}"))
                .unwrap_or_default();
            format!("Waiting for approval{stage}{subject}.")
        }
        status => strip(
            &pipeline["summary"]
                .as_str()
                .map_or_else(|| format!("{status}{place}."), str::to_owned),
        ),
    }
}

/// `pipelineStageRuns`: one row per stage attempt of `item`.
fn stage_runs(history: &[Value], item: &str) -> Vec<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut runs: std::collections::HashMap<String, Map<String, Value>> =
        std::collections::HashMap::new();
    for e in history {
        let Some(attempt) = e["attemptId"].as_str() else {
            continue;
        };
        if e["itemId"] != item {
            continue;
        }
        let key = format!("{}:{attempt}", js_str(&e["stageKey"]));
        if !runs.contains_key(&key) {
            order.push(key.clone());
        }
        let run = runs.entry(key).or_insert_with(|| {
            let mut m = Map::new();
            for (k, v) in [
                ("key", &e["stageKey"]),
                ("name", &e["name"]),
                ("attemptId", &e["attemptId"]),
                ("attempt", &e["attempt"]),
                ("itemId", &json!(item)),
                ("startedAt", &e["at"]),
                ("startReason", &e["startReason"]),
            ] {
                if !v.is_null() {
                    m.insert(k.into(), v.clone());
                }
            }
            m.insert("events".into(), json!([]));
            m
        });
        if let Some(Value::Array(ev)) = run.get_mut("events") {
            ev.push(e.clone());
        }
        let set = |run: &mut Map<String, Value>, pairs: &[(&str, Value)]| {
            for (k, v) in pairs {
                if !v.is_null() {
                    run.insert((*k).into(), v.clone());
                }
            }
        };
        match e["event"].as_str() {
            Some("spawn") => set(run, &[("status", json!("running"))]),
            Some("node_completed") => set(
                run,
                &[
                    ("status", json!("completed")),
                    ("completedAt", e["at"].clone()),
                    ("output", e["output"].clone()),
                    ("verdict", e["verdict"].clone()),
                ],
            ),
            Some("reconcile") if e["reasonKind"] == "environment" => set(
                run,
                &[
                    ("status", json!("paused")),
                    ("reason", json!("environment")),
                    ("error", e["reason"].clone()),
                ],
            ),
            Some("node_failed") => set(
                run,
                &[
                    ("status", json!("failed")),
                    ("completedAt", e["at"].clone()),
                    ("error", e["reason"].clone()),
                    ("retry", e["retry"].clone()),
                ],
            ),
            _ => {}
        }
    }
    order
        .into_iter()
        .filter_map(|k| runs.remove(&k))
        .map(Value::Object)
        .collect()
}

/// `compactPipelineStatus`: keep the status below the bridge's text ceiling.
fn compact(status: Value) -> Value {
    fn clip(v: &Value, chars: usize, depth: usize, field: &str) -> Value {
        match v {
            Value::String(s) if s.chars().count() > chars => {
                json!(format!(
                    "{} … [clipped]",
                    s.chars().take(chars).collect::<String>()
                ))
            }
            Value::Array(a) => {
                let page = depth == 1
                    && [
                        "items",
                        "stages",
                        "history",
                        "recoveryRequired",
                        "remainingItems",
                    ]
                    .contains(&field);
                let keep = if page {
                    a.len()
                } else if chars <= 120 {
                    3
                } else {
                    20
                };
                Value::Array(
                    a.iter()
                        .take(keep)
                        .map(|e| clip(e, chars, depth + 1, ""))
                        .collect(),
                )
            }
            Value::Object(_) if depth > 10 => json!("[details omitted]"),
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, e)| {
                        // IDs, statuses, dates and pagination cursors stay lossless.
                        let lossless = k == "id"
                            || k.ends_with("Id")
                            || k == "status"
                            || k.ends_with("At")
                            || ["seq", "stageKey", "key", "resumeAfter"].contains(&k.as_str());
                        (
                            k.clone(),
                            if lossless {
                                e.clone()
                            } else {
                                clip(e, chars, depth + 1, k)
                            },
                        )
                    })
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    let size = |v: &Value| v.to_string().chars().count();
    if size(&status) <= 40_000 {
        return status;
    }
    let mut out = clip(&status, 500, 0, "");
    out["outputCompacted"] = json!(true);
    if let Some(items) = out["items"].as_array_mut() {
        for i in items {
            i["stages"] = json!([]);
        }
    }
    while size(&out) > 40_000 && out["history"].as_array().is_some_and(|h| h.len() > 1) {
        if let Some(h) = out["history"].as_array_mut() {
            h.remove(0);
        }
    }
    if let Some(seq) = out["history"]
        .as_array()
        .and_then(|h| h.first())
        .map(|e| e["seq"].clone())
    {
        out["historyNextBeforeSeq"] = seq;
    }
    if size(&out) > 40_000 {
        let mut tighter = clip(&out, 120, 0, "");
        tighter["outputCompacted"] = json!(true);
        return tighter;
    }
    out
}

/// `activeEnvironmentBlock`: a diagnostic is active only for its own
/// unsettled item and attempt.
fn environment_block(meta: &Value, items: &[Value], checkpoint: Option<&(String, Value)>) -> Value {
    let block = &meta["environmentBlock"];
    if !block.is_object() {
        return Value::Null;
    }
    if block["itemId"].is_string()
        && !items.iter().any(|i| {
            i["id"] == block["itemId"]
                && matches!(i["status"].as_str(), Some("running" | "pending"))
        })
    {
        return Value::Null;
    }
    if let Some((key, state)) = checkpoint.filter(|(_, s)| s.is_object())
        && (block["itemId"] != state["currentItemId"]
            && !(block["itemId"].is_null() && state["currentItemId"].is_null())
            || block["nodeKey"] != key.as_str()
            || block["attemptId"].is_string() && block["attemptId"] != state["attemptId"])
    {
        return Value::Null;
    }
    block.clone()
}

const STAMP: &str = r#"to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')"#;

async fn recovery_records(c: &Caller, id: &str) -> Result<Vec<Value>, String> {
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object('id', id, 'toolName', tool_name, 'status', status, 'createdAt', {STAMP})::text
           FROM tool_actions WHERE user_id::text = $1 AND session_id::text = $2 AND pipeline_id::text = $3
            AND reviewed_at IS NULL AND status IN ('started', 'uncertain')"
    )))
    .bind(&c.user_id)
    .bind(&c.session_id)
    .bind(id)
    .fetch_all(&c.db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .iter()
        .filter_map(|r| serde_json::from_str(r).ok())
        .collect())
}

#[allow(clippy::too_many_lines)] // one port of the status handler
async fn status(c: &Caller, state: &Arc<AppState>, args: &Value) -> Result<String, String> {
    let pipeline = own(c, args).await?;
    let id = js_str(&pipeline["id"]);
    let full = reply(
        pipelines::get_one(
            State(state.clone()),
            Extension(principal(c).await),
            AxPath(id.clone()),
            RawQuery(None),
        )
        .await,
    )?;
    let nodes = full["nodes"].as_array().cloned().unwrap_or_default();
    let items = full["plan"].as_array().cloned().unwrap_or_default();
    let mut budget = full["budget"].clone();
    if let Value::Object(m) = &mut budget {
        m.remove("spendPerHour");
    }
    let meta = &pipeline["metadata"];
    let pending = matches!(
        pipeline["status"].as_str(),
        Some("awaiting_approval" | "paused" | "stopped")
    )
    .then(|| meta["pendingApproval"].clone())
    .filter(Value::is_object);
    let newest: Option<(String, String)> = sqlx::query_as(
        "SELECT node_key, state::text FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid ORDER BY seq DESC LIMIT 1",
    )
    .bind(&id)
    .fetch_optional(&c.db)
    .await
    .map_err(|e| e.to_string())?;
    let newest = newest.map(|(k, s)| (k, serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)));
    let partial = newest
        .as_ref()
        .map(|(_, s)| &s["partial"])
        .filter(|p| p.is_object());
    let include = args.get("includeHistory") != Some(&json!(false));
    let all: Vec<Value> = if include {
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT json_build_object('seq', seq, 'at', {STAMP}, 'event', event, 'stageKey', subject_id, 'payload', payload)::text
               FROM run_events WHERE subject = 'pipeline_node' AND run_id::text = $1
                AND payload->>'pipelineId' = $2 ORDER BY seq"
        )))
        .bind(js_str(&pipeline["sessionId"]))
        .bind(&id)
        .fetch_all(&c.db)
        .await
        .map_err(|e| e.to_string())?;
        rows.iter()
            .filter_map(|r| serde_json::from_str::<Value>(r).ok())
            .map(|mut e| {
                if let Some(Value::Object(payload)) =
                    e.as_object_mut().and_then(|m| m.remove("payload"))
                {
                    for (k, v) in payload {
                        e[k] = v;
                    }
                }
                e
            })
            .collect()
    } else {
        Vec::new()
    };
    let limit =
        usize::try_from(int(args, "historyLimit").map_or(20, |n| n.clamp(1, 50))).unwrap_or(20);
    let before = int(args, "historyBeforeSeq");
    let eligible: Vec<&Value> = all
        .iter()
        .filter(|e| before.is_none_or(|b| e["seq"].as_i64().unwrap_or(0) < b))
        .collect();
    let history: Vec<Value> = eligible[eligible.len().saturating_sub(limit)..]
        .iter()
        .map(|e| (*e).clone())
        .collect();
    let offset = usize::try_from(int(args, "itemOffset").map_or(0, |n| n.max(0))).unwrap_or(0);
    let item_limit =
        usize::try_from(int(args, "itemLimit").map_or(30, |n| n.clamp(1, 50))).unwrap_or(30);
    let remaining: Vec<&Value> = items
        .iter()
        .filter(|i| !matches!(i["status"].as_str(), Some("done" | "skipped")))
        .collect();
    let tokens_by = &meta["tokensByItem"];
    let denied = meta["deniedRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut out = json!({
        "id": id, "status": pipeline["status"], "summary": summary(&pipeline, &nodes, &items),
        "history": history, "historyIncluded": include, "historyTotal": all.len(),
        "historyNextBeforeSeq": if eligible.len() > history.len() { history.first().map_or(Value::Null, |e| e["seq"].clone()) } else { Value::Null },
        "budget": budget,
        "environmentBlock": environment_block(meta, &items, newest.as_ref()),
        "coordinatorRequest": meta["coordinatorRequest"], "policyRepair": meta["policyRepair"],
        "scopedApprovedCalls": if meta["approvedCalls"].is_array() { meta["approvedCalls"].clone() } else { json!([]) },
        "denialHistory": denial_history(meta),
        "resumeAfter": meta["resumeAfter"], "deferredItemId": meta["deferredItemId"],
        "deferredReason": meta["deferredReason"], "deferredWakeError": meta["deferredWakeError"],
        "pendingDecision": meta["pendingDecision"], "readOnlyViolation": meta["readOnlyViolation"],
        "deniedRequests": denied[denied.len().saturating_sub(20)..],
        "deniedRequestCount": denied.len(),
        "permissionProfile": meta["permissionProfile"], "interruption": meta["interruption"],
        "recoveryRequired": recovery_records(c, &id).await?,
        "pendingItemEdits": if meta["pendingItemEdits"].is_array() { meta["pendingItemEdits"].clone() } else { json!([]) },
        "stages": nodes.iter().map(|n| json!({ "key": n["nodeKey"], "name": n["name"], "status": n["status"], "attempt": n["visits"],
            "provider": meta["stageProviders"][n["nodeKey"].as_str().unwrap_or_default()].clone(),
            "output": strip(n["output"].as_str().unwrap_or_default()), "error": n["error"] })).collect::<Vec<_>>(),
        "currentItemId": items.iter().find(|i| i["status"] == "running").map(|i| i["id"].clone()),
        "maxParallelItems": pipeline["maxParallelItems"],
        "lanes": items.iter().filter(|i| i["lane"].is_object() && i["lane"]["state"] != "done").map(|i| json!({
            "itemId": i["id"], "title": i["title"], "state": i["lane"]["state"], "stage": i["lane"]["stage"],
            "worktree": i["lane"]["worktree"]["path"], "queueReason": i["lane"]["queueReason"],
            "mergeState": i["lane"]["mergeState"], "block": i["lane"]["block"] })).collect::<Vec<_>>(),
        "itemTotal": items.len(),
        "itemNextOffset": if offset + item_limit < items.len() { json!(offset + item_limit) } else { Value::Null },
        "items": items.iter().skip(offset).take(item_limit).map(|i| json!({ "id": i["id"], "title": i["title"], "status": i["status"],
            "tokensSpent": tokens_by[i["id"].as_str().unwrap_or_default()].clone(),
            "stages": stage_runs(&history, i["id"].as_str().unwrap_or_default()),
            "result": strip(i["result"].as_str().unwrap_or_default()) })).collect::<Vec<_>>(),
        "remainingItemCount": remaining.len(),
        "remainingItems": remaining.iter().skip(offset).take(item_limit).map(|i| i["title"].clone()).collect::<Vec<_>>(),
    });
    if pipeline["status"] == "awaiting_approval" && pending.is_none() {
        out["recovery"] = json!({ "reason": "Orphaned waiting state: no actionable approval is attached.",
            "action": "stop_pipeline, then resume_pipeline from the saved checkpoint to reissue the question" });
    }
    if let Some(mut pending) = pending {
        pending["answer"] = json!(
            "The user answers it in the approval prompt, or call answer_pipeline_approval to ask them here."
        );
        out["pendingApproval"] = pending;
    }
    if let (Some(partial), Some((key, _))) = (partial, &newest) {
        let t = strip(partial["text"].as_str().unwrap_or_default());
        let skip = t.chars().count().saturating_sub(2000);
        out["incompleteAttempt"] = json!({ "incomplete": true, "stage": key, "attemptId": partial["attemptId"],
            "itemId": partial["itemId"], "savedAt": partial["at"], "output": t.chars().skip(skip).collect::<String>(),
            "note": "Progress of an interrupted stage attempt, not a finished result. Resuming continues this attempt." });
    }
    Ok(compact(out).to_string())
}

// ── stop / resume ────────────────────────────────────────────────────────

async fn stop(c: &Caller, state: &Arc<AppState>, args: &Value) -> Result<String, String> {
    let pipeline = own(c, args).await?;
    let id = js_str(&pipeline["id"]);
    let r = pipelines::stop(
        State(state.clone()),
        Extension(principal(c).await),
        AxPath(id.clone()),
    )
    .await;
    let stopped = reply(r)?["stopped"] == true;
    Ok(json!({ "id": id, "stopped": stopped, "status": if stopped { json!("stopped") } else { pipeline["status"].clone() }, "resumable": stopped }).to_string())
}

/// The profile's repositories must lie in the session's accessible folders.
async fn profile_in_scope(
    c: &Caller,
    state: &Arc<AppState>,
    p: &Principal,
    profile: &Value,
) -> bool {
    let Ok(Some(s)) = crate::routes::sessions::find_any(&c.db, &c.session_id).await else {
        return false;
    };
    let Ok(fs) = crate::routes::sessions::files::session_fs(state, p, &s, &[]).await else {
        return false;
    };
    std::iter::once(&profile["repoPath"])
        .chain(profile["repoPaths"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .all(|r| fs.resolve(r).is_ok())
}

/// `approved && replyAnswer(response) === 'approve'`.
fn granted(a: &Value) -> bool {
    a["approved"] == true
        && octipus_agent::pipeline_stops::reply_answer(a["response"].as_str().unwrap_or_default())
            == Some(true)
}

/// The approval prompt of a token-pool or profile change.
async fn ask(c: &Caller, state: &Arc<AppState>, summary: &str, question: &str) -> bool {
    let me = agent(c, state);
    let cancel = me
        .as_ref()
        .and_then(|a| crate::agent_host::live_manager(state)?.get(&a.id))
        .map_or_else(tokio_util::sync::CancellationToken::new, |h| h.cancelled());
    let ask = crate::approvals::Ask {
        user: &c.user_id,
        session: &c.session_id,
        agent: me.as_ref().map_or("", |a| a.id.as_str()),
        summary,
        question,
        options: Some(vec!["Approve".into(), "Deny".into()]),
        kind: "gate",
    };
    match state
        .approvals
        .ask(state, ask, Duration::from_hours(1), cancel)
        .await
    {
        Ok(a) => granted(&a),
        Err(err) => {
            tracing::error!(?err, "pipeline approval failed");
            false
        }
    }
}

/// `resumeFrom`: schedule the resume from `from_stage` (a node key), or the
/// newest checkpoint.
async fn resume_from(
    c: &Caller,
    state: &Arc<AppState>,
    id: &str,
    from_stage: Option<&str>,
) -> Result<String, String> {
    let checkpoint: Option<String> = sqlx::query_scalar(
        "SELECT node_key FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid AND ($2::text IS NULL OR node_key = $2)
          ORDER BY seq DESC LIMIT 1",
    )
    .bind(id)
    .bind(from_stage)
    .fetch_optional(&c.db)
    .await
    .map_err(|e| e.to_string())?;
    let Some(found) = checkpoint else {
        return Err("No saved checkpoint for this stage".into());
    };
    let recovery = recovery_records(c, id).await?;
    let body = from_stage.map_or_else(|| json!({}), |s| json!({ "fromStage": s }));
    let unattended = nobody_answers(c, state).await?;
    let r = pipelines::resume_as(
        State(state.clone()),
        Extension(principal(c).await),
        AxPath(id.to_owned()),
        NodeBody(body.to_string().into()),
        unattended,
    )
    .await;
    reply(r)?;
    Ok(json!({ "id": id, "status": "resuming", "fromStage": found, "recoveryRequired": recovery,
        "message": "Resume scheduled. Check get_pipeline_status for replay approval or stage progress." }).to_string())
}

/// Whether nobody can answer a prompt of a pipeline that `c` starts or
/// resumes: the rule for the actions of its turn.
async fn nobody_answers(c: &Caller, state: &Arc<AppState>) -> Result<bool, String> {
    if !c.unattended || c.monitor {
        return Ok(c.unattended);
    }
    let env = crate::routes::sessions::turn_environment(
        state,
        &c.user_id,
        c.workspace_id.as_deref(),
        &c.session_id,
    )
    .await?;
    Ok(env.is_none_or(|(profile, _)| {
        octipus_tools::middleware::EnvironmentPolicy::from_profile(&profile).background != "ask"
    }))
}

#[allow(clippy::too_many_lines)] // one port of the resume handler
async fn resume(c: &Caller, state: &Arc<AppState>, args: &Value) -> Result<String, String> {
    let pipeline = own(c, args).await?;
    let id = js_str(&pipeline["id"]);
    let status = js_str(&pipeline["status"]);
    if matches!(status.as_str(), "running" | "awaiting_approval") {
        return Err(format!("Pipeline is already {status}"));
    }
    let p = principal(c).await;
    let full = reply(
        pipelines::get_one(
            State(state.clone()),
            Extension(p.clone()),
            AxPath(id.clone()),
            RawQuery(None),
        )
        .await,
    )?;
    let nodes = full["nodes"].as_array().cloned().unwrap_or_default();
    let node_key = match args.get("fromStage") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(
            nodes
                .iter()
                .find(|n| n["nodeKey"] == s.as_str() || n["name"] == s.as_str())
                .map(|n| js_str(&n["nodeKey"]))
                .ok_or_else(|| format!("Unknown stage: {s}"))?,
        ),
        Some(_) => return Err("fromStage must be a stage name or key".into()),
    };
    if let Some(skip) = args.get("skipItems").filter(|v| !v.is_null()) {
        let ids: Vec<String> = skip
            .as_array()
            .and_then(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect())
            .ok_or("skipItems must be plan item ids")?;
        let evidence = text(args, "evidence")
            .map(|e| e.trim().to_owned())
            .filter(|e| !e.is_empty())
            .ok_or("skipItems needs evidence: the commit and check that show the work is done")?;
        let known: Vec<String> =
            sqlx::query_scalar("SELECT id::text FROM plan_items WHERE pipeline_id = $1::uuid")
                .bind(&id)
                .fetch_all(&c.db)
                .await
                .map_err(|e| e.to_string())?;
        // Every id is checked before any is written: a bad batch changes nothing.
        let unknown: Vec<String> = ids
            .iter()
            .filter(|i| !known.contains(i))
            .map(|i| format!("'{i}'"))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "No plan item {} on this pipeline; nothing was skipped",
                unknown.join(", ")
            ));
        }
        let result: String = format!("Already delivered by earlier work: {evidence}")
            .chars()
            .take(4000)
            .collect();
        sqlx::query(
            "UPDATE plan_items SET status = 'skipped', result = $3, updated_at = now()
              WHERE pipeline_id = $1::uuid AND id::text = ANY($2) AND status NOT IN ('done', 'skipped')",
        )
        .bind(&id)
        .bind(&ids)
        .bind(&result)
        .execute(&c.db)
        .await
        .map_err(|e| e.to_string())?;
    }
    let profile_arg = args.get("permissionProfile").filter(|v| !v.is_null());
    let budget_arg = args.get("tokenBudget").filter(|v| !v.is_null());
    if budget_arg.is_none() && profile_arg.is_none() {
        return resume_from(c, state, &id, node_key.as_deref()).await;
    }
    let spent = full["budget"]["spent"].as_i64().unwrap_or(0);
    let budget = budget_arg
        .map_or_else(|| full["budget"]["pool"].as_i64(), Value::as_i64)
        .filter(|b| *b > spent);
    let Some(budget) = budget else {
        return Err("tokenBudget must be a positive integer greater than recorded spend".into());
    };
    let profile = match profile_arg {
        None => None,
        Some(raw) => {
            if !pipelines::profile_valid(raw) {
                return Err("Invalid run permission profile".into());
            }
            let profile = pipelines::complete_profile(raw);
            if !profile_in_scope(c, state, &p, &profile).await {
                return Err("A repository is outside the accessible workspace directories".into());
            }
            Some(profile)
        }
    };
    let shown = profile
        .as_ref()
        .map(|p| {
            format!(
                "\nRun permission profile:\n{}",
                serde_json::to_string_pretty(p).unwrap_or_default()
            )
        })
        .unwrap_or_default();
    let disclosure = profile
        .as_ref()
        .map(octipus_agent::pipeline_walk::profile_disclosure)
        .unwrap_or_default();
    let summary = format!(
        "Resume pipeline \"{}\" with total token pool {budget} ({spent} spent)?{shown}",
        js_str(&pipeline["title"])
    );
    let question = format!(
        "Approve this run scope and token pool, then resume the saved checkpoint? {disclosure} If allowCheckpointReplay is enabled, completed stage effects may repeat; uncertain outcomes still need inspection."
    );
    let (c, state) = (c.clone(), state.clone());
    let id2 = id.clone();
    tokio::spawn(async move {
        if !ask(&c, &state, &summary, &question).await {
            return;
        }
        let applied: Result<(), String> = async {
            let p = principal(&c).await;
            reply(
                pipelines::settings(
                    State(state.clone()),
                    Extension(p.clone()),
                    AxPath(id2.clone()),
                    NodeBody(json!({ "tokenBudget": budget }).to_string().into()),
                )
                .await,
            )?;
            if let Some(profile) = profile {
                reply(
                    pipelines::permission_profile(
                        State(state.clone()),
                        Extension(p),
                        AxPath(id2.clone()),
                        NodeBody(json!({ "profile": profile }).to_string().into()),
                    )
                    .await,
                )?;
            }
            resume_from(&c, &state, &id2, node_key.as_deref())
                .await
                .map(|_| ())
        }
        .await;
        if let Err(err) = applied {
            tracing::error!(%err, pipeline_id = id2, "Pipeline top-up failed");
        }
    });
    Ok(json!({ "id": id, "decided": false, "presented": true,
        "message": "Run profile or token pool change awaits the user; the run has not resumed." })
    .to_string())
}

// ── answer_pipeline_approval ─────────────────────────────────────────────

async fn answer(c: &Caller, state: &Arc<AppState>, args: &Value) -> Result<String, String> {
    let pipeline = own(c, args).await?;
    let id = js_str(&pipeline["id"]);
    let pending = &pipeline["metadata"]["pendingApproval"];
    if !pending.is_object() {
        return Err(if pipeline["status"] == "awaiting_approval" {
            "Orphaned approval state: no actionable request is attached. Stop this pipeline, then resume_pipeline from the saved checkpoint to issue a fresh approval.".into()
        } else {
            "This pipeline is not waiting on an approval".into()
        });
    }
    // The model forwards the question; only the user's answer counts.
    // ponytail: the walker publishes only `conversation` approvals, so the
    // worker-request forwarding of pipeline-tools.ts has no producer here.
    if pending["kind"] != "conversation" {
        return Err("This approval was not raised by the walker's conversation prompt; stop and resume the pipeline to issue a fresh question.".into());
    }
    let request = js_str(&pending["requestId"]);
    let live = state
        .approvals
        .pending(Some(&c.user_id))
        .into_iter()
        .find(|p| p.id == request && p.session == c.session_id);
    let presented = live.is_some();
    if let Some(prompt) = live {
        // Shown again to the user, who alone answers it.
        crate::routes::channels::approvals::announce(
            Arc::clone(state),
            prompt.user.clone(),
            prompt.public(crate::approvals::Audience::Event),
        );
    }
    Ok(json!({ "id": id, "decided": false, "requestId": request, "presented": presented,
        "reason": if presented { "The original approval is shown to the user. Await their answer; do not poll." }
            else { "This approval is stale after a disconnect or restart. Stop and resume the pipeline to issue a fresh question." } }).to_string())
}

// ── update_pipeline_items ────────────────────────────────────────────────

fn strings(v: &Value, max: usize, what: &str, allow_empty: bool) -> Result<Vec<String>, String> {
    let a = v
        .as_array()
        .ok_or_else(|| format!("{what} must be an array of strings"))?;
    if a.len() > max {
        return Err(format!("{what} has more than {max} entries"));
    }
    a.iter()
        .map(|s| {
            s.as_str()
                .filter(|s| allow_empty || !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("{what} must be an array of non-empty strings"))
        })
        .collect()
}

/// The lane fields of an added or updated item.
fn lane_fields(item: &Value, into: &mut Map<String, Value>) -> Result<(), String> {
    if let Some(d) = item.get("dependsOn").filter(|v| !v.is_null()) {
        into.insert(
            "dependsOn".into(),
            json!(strings(d, 100, "dependsOn", false)?),
        );
    }
    if let Some(t) = item.get("touches") {
        into.insert(
            "touches".into(),
            json!(octipus_agent::pipeline_lanes::normalize_touches(Some(t))?),
        );
    }
    if let Some(par) = item.get("parallel").filter(|v| !v.is_null()) {
        if !matches!(par.as_str(), Some("auto" | "serial")) {
            return Err("parallel must be 'auto' or 'serial'".into());
        }
        into.insert("parallel".into(), par.clone());
    }
    Ok(())
}

fn title_of(v: Option<&Value>, what: &str) -> Result<String, String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.chars().count() <= 500)
        .map(str::to_owned)
        .ok_or_else(|| format!("{what}.title must be 1-500 characters"))
}

/// `pipelineItemEditSchema`: the edit, defaults applied.
#[allow(clippy::too_many_lines)] // one schema, field by field
fn parse_edit(rest: &Map<String, Value>) -> Result<Value, String> {
    let mut edit = Map::new();
    edit.insert(
        "skip".into(),
        json!(
            rest.get("skip")
                .map_or(Ok(vec![]), |v| strings(v, 200, "skip", true))?
        ),
    );
    let mut add = Vec::new();
    for item in rest.get("add").map_or(Ok(&[][..]), |v| {
        v.as_array()
            .map(Vec::as_slice)
            .ok_or("add must be an array")
    })? {
        if add.len() >= 100 {
            return Err("add has more than 100 entries".into());
        }
        let mut m = Map::new();
        m.insert("title".into(), json!(title_of(item.get("title"), "add")?));
        if let Some(d) = item.get("detail").filter(|v| !v.is_null()) {
            m.insert(
                "detail".into(),
                json!(
                    d.as_str()
                        .filter(|d| d.chars().count() <= 20_000)
                        .ok_or("add.detail is too long")?
                ),
            );
        }
        if let Some(a) = item.get("acceptance").filter(|v| !v.is_null()) {
            m.insert(
                "acceptance".into(),
                json!(strings(a, 100, "acceptance", false)?),
            );
        }
        if let Some(b) = item.get("beforeItemId").filter(|v| !v.is_null()) {
            m.insert(
                "beforeItemId".into(),
                json!(
                    b.as_str()
                        .filter(|b| !b.is_empty())
                        .ok_or("beforeItemId must be a non-empty string")?
                ),
            );
        }
        lane_fields(item, &mut m)?;
        add.push(Value::Object(m));
    }
    edit.insert("add".into(), json!(add));
    if let Some(r) = rest.get("reopen").filter(|v| !v.is_null()) {
        edit.insert("reopen".into(), json!(strings(r, 200, "reopen", false)?));
    }
    if let Some(u) = rest.get("update").filter(|v| !v.is_null()) {
        let list = u.as_array().ok_or("update must be an array")?;
        if list.len() > 100 {
            return Err("update has more than 100 entries".into());
        }
        let mut out = Vec::new();
        for item in list {
            let o = item.as_object().ok_or("update entries must be objects")?;
            if let Some(k) = o.keys().find(|k| {
                ![
                    "id",
                    "title",
                    "detail",
                    "acceptance",
                    "dependsOn",
                    "touches",
                    "parallel",
                ]
                .contains(&k.as_str())
            }) {
                return Err(format!("Unrecognized key in update: {k}"));
            }
            let mut m = Map::new();
            m.insert(
                "id".into(),
                json!(
                    item["id"]
                        .as_str()
                        .filter(|i| !i.is_empty())
                        .ok_or("update.id must be a non-empty string")?
                ),
            );
            if o.contains_key("title") {
                m.insert("title".into(), json!(title_of(o.get("title"), "update")?));
            }
            if let Some(d) = o.get("detail") {
                m.insert(
                    "detail".into(),
                    json!(
                        d.as_str()
                            .filter(|d| d.chars().count() <= 20_000)
                            .ok_or("update.detail is too long")?
                    ),
                );
            }
            if let Some(a) = o.get("acceptance") {
                m.insert(
                    "acceptance".into(),
                    json!(strings(a, 100, "acceptance", false)?),
                );
            }
            lane_fields(item, &mut m)?;
            out.push(Value::Object(m));
        }
        edit.insert("update".into(), json!(out));
    }
    if let Some(o) = rest.get("order").filter(|v| !v.is_null()) {
        edit.insert("order".into(), json!(strings(o, 500, "order", false)?));
    }
    let evidence = rest
        .get("evidence")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|e| !e.is_empty() && e.chars().count() <= 4000)
        .ok_or("evidence must be 1-4000 characters: the user decision or verification evidence")?;
    edit.insert("evidence".into(), json!(evidence));
    Ok(Value::Object(edit))
}

/// `pipelineRepository.queueItemEdit`.
#[allow(clippy::too_many_lines)] // one transaction of checks
async fn queue_edit(db: &sqlx::PgPool, id: &str, edit: &Value) -> Result<(), String> {
    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT status::text, COALESCE(metadata, '{}'::jsonb)::text FROM pipelines WHERE id = $1::uuid FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let (status, meta) = row
        .filter(|(s, _)| s != "completed")
        .ok_or("Pipeline is not active; resume it before editing items")?;
    let mut meta: Value = serde_json::from_str(&meta).map_err(|e| e.to_string())?;
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id::text, title, status::text, COALESCE(depends_on, '[]'::jsonb)::text FROM plan_items WHERE pipeline_id = $1::uuid",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let known = |i: &str| rows.iter().any(|r| r.0 == i);
    let updates: Vec<&Value> = edit["update"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let adds: Vec<&Value> = edit["add"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let touched: Vec<String> = strs(&edit["skip"])
        .into_iter()
        .chain(strs(&edit["reopen"]))
        .chain(updates.iter().map(|u| js_str(&u["id"])))
        .chain(strs(&edit["order"]))
        .collect();
    if let Some(i) = touched.iter().find(|i| !known(i)) {
        return Err(format!("Unknown pipeline item: {i}"));
    }
    if let Some(b) = adds
        .iter()
        .filter_map(|a| a["beforeItemId"].as_str())
        .find(|b| !known(b))
    {
        return Err(format!("Unknown insertion target: {b}"));
    }
    if let Some(d) = adds
        .iter()
        .chain(&updates)
        .flat_map(|i| strs(&i["dependsOn"]))
        .find(|d| !known(d))
    {
        return Err(format!("Unknown dependsOn id: {d}"));
    }
    let deps: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            updates
                .iter()
                .find(|u| u["id"] == r.0.as_str())
                .and_then(|u| u.get("dependsOn"))
                .map_or_else(
                    || strs(&serde_json::from_str(&r.3).unwrap_or(Value::Null)),
                    strs,
                )
        })
        .collect();
    let nodes: Vec<octipus_agent::pipeline_lanes::DependencyNode<'_>> = rows
        .iter()
        .zip(&deps)
        .map(|(r, d)| (r.0.as_str(), r.1.as_str(), d.as_slice()))
        .collect();
    octipus_agent::pipeline_lanes::check_dependencies(&nodes)?;
    let order = strs(&edit["order"]);
    if order.iter().collect::<HashSet<_>>().len() != order.len() {
        return Err("order contains duplicate item ids".into());
    }
    let active = touched
        .iter()
        .any(|i| rows.iter().any(|r| &r.0 == i && r.2 == "running"));
    if !matches!(status.as_str(), "paused" | "stopped" | "failed") && active {
        return Err("Cannot edit the active item; stop the pipeline first".into());
    }
    let mut edits = meta["pendingItemEdits"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if edits.len() >= 20 {
        return Err("Too many pending item edits; wait for the next item boundary".into());
    }
    edits.push(edit.clone());
    meta["pendingItemEdits"] = json!(edits);
    sqlx::query(
        "UPDATE pipelines SET metadata = $2::jsonb, updated_at = now() WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(meta.to_string())
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    octipus_agent::work_plan::sync_work_plan(&mut tx, id)
        .await
        .map_err(|e| format!("{e:?}"))?;
    tx.commit().await.map_err(|e| e.to_string())
}

#[allow(clippy::too_many_lines)] // one port of the update handler
async fn update_items(c: &Caller, state: &Arc<AppState>, args: &Value) -> Result<String, String> {
    let pipeline = own(c, args).await?;
    let id = js_str(&pipeline["id"]);
    let mut rest = args.as_object().cloned().unwrap_or_default();
    rest.remove("id");
    let [lanes, parallel, budget, repo] =
        ["resumeLanes", "maxParallelItems", "tokenBudget", "repoPath"]
            .map(|k| rest.remove(k).filter(|v| !v.is_null()));
    let edit = parse_edit(&rest)?;
    let p = principal(c).await;
    let mut settings = Map::new();
    let setting = |body: Value| {
        pipelines::settings(
            State(state.clone()),
            Extension(p.clone()),
            AxPath(id.clone()),
            NodeBody(body.to_string().into()),
        )
    };
    // Run settings and lane resumes apply now, also while the run goes.
    if let Some(r) = &repo {
        let r = r.as_str().ok_or("repoPath must be an absolute path")?;
        settings.insert(
            "repoPath".into(),
            reply(setting(json!({ "repoPath": r })).await)?["repoPath"].clone(),
        );
    }
    if let Some(n) = &parallel {
        let n = n
            .as_i64()
            .filter(|n| (1..=32).contains(n) && n.to_string() != "0")
            .ok_or("maxParallelItems must be an integer from 1 to 32")?;
        reply(setting(json!({ "maxParallelItems": n })).await)?;
        settings.insert("maxParallelItems".into(), json!(n));
    }
    if let Some(lanes) = &lanes {
        let lanes = lanes
            .as_array()
            .and_then(|a| {
                a.iter()
                    .map(|x| x.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or("resumeLanes must be plan item ids")?;
        if !lanes.is_empty() {
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT id::text, lane->>'state' FROM plan_items WHERE pipeline_id = $1::uuid",
            )
            .bind(&id)
            .fetch_all(&c.db)
            .await
            .map_err(|e| e.to_string())?;
            let bad: Vec<&str> = lanes
                .iter()
                .filter(|l| {
                    !rows
                        .iter()
                        .any(|r| &r.0 == *l && r.1.as_deref() == Some("blocked"))
                })
                .map(String::as_str)
                .collect();
            if !bad.is_empty() {
                return Err(format!(
                    "Not a blocked lane on this pipeline: {}",
                    bad.join(", ")
                ));
            }
            sqlx::query("UPDATE plan_items SET lane = lane || '{\"resumeRequested\": true}'::jsonb, updated_at = now() WHERE pipeline_id = $1::uuid AND id::text = ANY($2)")
                .bind(&id).bind(&lanes).execute(&c.db).await.map_err(|e| e.to_string())?;
            settings.insert("resumedLanes".into(), json!(lanes));
        }
    }
    if let Some(b) = &budget {
        let spent = reply(
            pipelines::get_one(
                State(state.clone()),
                Extension(p.clone()),
                AxPath(id.clone()),
                RawQuery(None),
            )
            .await,
        )?["budget"]["spent"]
            .as_i64()
            .unwrap_or(0);
        let b = b
            .as_i64()
            .filter(|b| *b > spent)
            .ok_or("tokenBudget must be a positive integer greater than recorded spend")?;
        let (c2, state2, p2, id2) = (c.clone(), state.clone(), p.clone(), id.clone());
        let summary = format!(
            "Raise the token pool of pipeline \"{}\" to {b} ({spent} spent)? The run keeps going.",
            js_str(&pipeline["title"])
        );
        tokio::spawn(async move {
            if !ask(
                &c2,
                &state2,
                &summary,
                "Approve the larger pool for this run?",
            )
            .await
            {
                return;
            }
            let r = pipelines::settings(
                State(state2),
                Extension(p2),
                AxPath(id2.clone()),
                NodeBody(json!({ "tokenBudget": b }).to_string().into()),
            )
            .await;
            if let Err(err) = reply(r) {
                tracing::error!(%err, pipeline_id = id2, "Pipeline budget raise failed");
            }
        });
        settings.insert(
            "tokenBudget".into(),
            json!({ "requested": b, "decided": false }),
        );
    }
    let nothing = ["skip", "add", "reopen", "update", "order"]
        .iter()
        .all(|k| edit[*k].as_array().is_none_or(Vec::is_empty));
    let merge = |base: Value| {
        let mut m = base.as_object().cloned().unwrap_or_default();
        m.extend(settings.clone());
        Value::Object(m).to_string()
    };
    if nothing {
        return Ok(merge(
            json!({ "id": id, "applied": true, "appliesAt": "now" }),
        ));
    }
    queue_edit(&c.db, &id, &edit).await?;
    let mut shown = edit.as_object().cloned().unwrap_or_default();
    shown.insert("id".into(), json!(id));
    if matches!(
        pipeline["status"].as_str(),
        Some("paused" | "stopped" | "failed")
    ) {
        octipus_agent::pipeline_stops::apply_item_edits(&c.db, &id).await?;
        shown.extend([
            ("applied".into(), json!(true)),
            ("appliesAt".into(), json!("before_resume")),
        ]);
    } else {
        shown.extend([
            ("queued".into(), json!(true)),
            ("appliesAt".into(), json!("next_stage_boundary")),
        ]);
    }
    Ok(merge(Value::Object(shown)))
}

// ── list_lanes ───────────────────────────────────────────────────────────

/// `describeModel` and the availability this process can judge cheaply: a CLI
/// model needs its binary.
// ponytail: no provider circuit-breaker signal (no RouteHost here); an API
// model reads as available. Wire the production RouteHost when it lands.
async fn show(state: &Arc<AppState>, row: Option<&ModelConfigRow>) -> String {
    let Some(r) = row else { return "none".into() };
    let label = octipus_agent::swarm::describe_model(&r.model_id, &r.name);
    if let Some(tool) =
        octipus_tools::cli_agent::worker::cli_tool_for(&r.model_id).filter(|_| r.provider == "cli")
    {
        let installed = match crate::routes::settings::ctx(state).await {
            Ok(ctx) => crate::routes::onboarding::summary::cli_binary(&ctx, tool.name)
                .await
                .is_some(),
            Err(_) => true,
        };
        if !installed {
            return format!("{label} — unavailable: CLI '{}' not installed", tool.name);
        }
    }
    let set = if r.from_workspace {
        " (set by this workspace)"
    } else {
        ""
    };
    format!("{label}{set} — available")
}

async fn lanes(c: &Caller, state: &Arc<AppState>) -> Result<String, String> {
    let registry = ModelRegistry::new(c.db.clone());
    let space = matches!(
        principal(c).await.workspace,
        Some(crate::pipeline::Workspace::Shared { .. })
    );
    let who = Requester {
        user_id: Some(&c.user_id),
        in_space: space,
        space_role: None,
        sponsor: None,
        workspace: c.workspace_id.as_deref(),
        role: None,
    };
    let mut out = Vec::new();
    for lane in ["build", "verify", "everyday", "research"] {
        let primary = resolve_by_topic(&registry, &|_| false, who, lane, false, true).await;
        let backup = resolve_by_topic(&registry, &|_| false, who, lane, true, false).await;
        out.push(format!(
            "{lane}:\n  primary: {}\n  backup: {}\n  executor (planned children): {}",
            shown(state, primary).await,
            shown(state, backup).await,
            executor(c, state, &registry, lane).await?,
        ));
    }
    let mut roles = Vec::new();
    for set in workspace_settings(&registry, c.workspace_id.as_deref(), Some(&c.user_id))
        .await
        .map_err(|e| e.to_string())?
    {
        if let Some(role) = &set.role {
            let model = set.model(&registry).await.map(Some);
            roles.push(format!("  {role}: {}", shown(state, model).await));
        }
    }
    if !roles.is_empty() {
        out.push(format!(
            "roles (a child with one of these roles runs on this model instead of its lane's primary; one with a plan runs on the lane's executor, where there is one):\n{}",
            roles.join("\n")
        ));
    }
    Ok(out.join("\n"))
}

/// A lane's binding; a workspace setting that cannot be used says why.
async fn shown(
    state: &Arc<AppState>,
    found: Result<Option<ModelConfigRow>, ResolveError>,
) -> String {
    match found {
        Ok(row) => show(state, row.as_ref()).await,
        Err(ResolveError::Workspace(why)) => why,
        Err(_) => "none".into(),
    }
}

/// What runs the planned children of `lane`.
async fn executor(
    c: &Caller,
    state: &Arc<AppState>,
    registry: &ModelRegistry,
    lane: &str,
) -> Result<String, String> {
    let set = workspace_setting(
        registry,
        c.workspace_id.as_deref(),
        Some(&c.user_id),
        lane,
        None,
        Slot::Executor,
    )
    .await
    .map_err(|e| e.to_string())?;
    if let Some(set) = set {
        return Ok(shown(state, set.model(registry).await.map(Some)).await);
    }
    let name: Option<String> =
        sqlx::query_scalar("SELECT executor_model FROM topics_config WHERE topic = $1")
            .bind(lane)
            .fetch_optional(&c.db)
            .await
            .map_err(|e| e.to_string())?
            .flatten();
    let Some(name) = name else {
        return Ok("none (planned children run like the others)".to_owned());
    };
    let row = if octipus_models::registry::is_plugin_model_name(&name) {
        registry.get_bound_plugin_model(&name).await
    } else {
        registry.get_model(&name).await
    };
    Ok(match row.ok().flatten() {
        Some(row) => show(state, Some(&row)).await,
        None => format!("{name} — not registered or not visible to you"),
    })
}

// ── entry ────────────────────────────────────────────────────────────────

pub(crate) async fn call(c: &Caller, name: &str, args: Value) -> Result<String, String> {
    let state = c.state.upgrade().ok_or("front shut down")?;
    match name {
        "create_pipeline" => create(c, &state, &args, false).await,
        "invoke_recipe" => create(c, &state, &args, true).await,
        "list_recipes" | "list_pipeline_templates" => {
            let all = templates(&state, &principal(c).await).await?;
            let recipes = name == "list_recipes";
            Ok(if all.is_empty() {
                if recipes {
                    "No recipes configured. Ask the user to create one in the Pipelines page.".into()
                } else {
                    "No pipeline templates configured. Ask the user to create pipeline templates in the Pipelines page.".into()
                }
            } else {
                template_lines(&all, recipes)
            })
        }
        "get_pipeline_status" => tokio::time::timeout(STATUS_TIMEOUT, status(c, &state, &args))
            .await
            .map_err(|_| "Pipeline status read timed out after 15 seconds; storage may be unavailable. No run lock was acquired.".to_owned())?,
        "stop_pipeline" => stop(c, &state, &args).await,
        "resume_pipeline" => resume(c, &state, &args).await,
        "answer_pipeline_approval" => answer(c, &state, &args).await,
        "update_pipeline_items" => update_items(c, &state, &args).await,
        "list_lanes" => lanes(c, &state).await,
        _ => Err(format!("Tool \"{name}\" is not available on this backend yet.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_needs_an_approving_answer() {
        let g = |v| super::granted(&v);
        assert!(g(json!({"approved": true, "response": "Approve"})));
        assert!(g(json!({"approved": true, "response": "approved"})));
        assert!(!g(json!({"approved": true, "response": "Deny"})));
        assert!(!g(json!({"approved": true, "response": "maybe later"})));
        assert!(!g(json!({"approved": false, "response": "Approve"})));
    }

    #[test]
    fn status_helpers_follow_node() {
        let pipeline = json!({ "status": "running", "currentNodeKey": "n1", "summary": "old", "metadata": {} });
        let nodes = [json!({ "nodeKey": "n1", "name": "Build" })];
        let items = [json!({ "id": "i1", "title": "T", "status": "running" })];
        assert_eq!(
            summary(&pipeline, &nodes, &items),
            "Running at \"Build\" for \"T\"."
        );
        let h = vec![
            json!({ "seq": 1, "stageKey": "n1", "event": "spawn", "itemId": "i1", "attemptId": "a", "name": "Build", "at": "t0" }),
            json!({ "seq": 2, "stageKey": "n1", "event": "node_completed", "itemId": "i1", "attemptId": "a", "at": "t1", "output": "ok" }),
            json!({ "seq": 3, "stageKey": "n1", "event": "spawn", "itemId": "other", "attemptId": "b" }),
        ];
        let runs = stage_runs(&h, "i1");
        assert_eq!(
            (
                runs.len(),
                runs[0]["status"].clone(),
                runs[0]["events"].as_array().map(Vec::len)
            ),
            (1, json!("completed"), Some(2))
        );
        let big = json!({ "id": "p", "status": "x", "items": [{ "id": "i", "title": "x".repeat(60_000), "stages": [1] }], "history": [] });
        let c = compact(big);
        assert_eq!(c["outputCompacted"], true);
        assert!(
            c["items"][0]["title"]
                .as_str()
                .is_some_and(|t| t.ends_with("[clipped]"))
        );
        assert_eq!(c["id"], "p");
    }

    #[test]
    fn item_edits_are_validated_like_the_zod_schema() {
        let obj = |v: Value| v.as_object().cloned().unwrap_or_default();
        let ok = parse_edit(&obj(
            json!({ "skip": ["a"], "add": [{ "title": " T " }], "evidence": " why " }),
        ))
        .unwrap();
        assert_eq!(
            (ok["add"][0]["title"].clone(), ok["evidence"].clone()),
            (json!("T"), json!("why"))
        );
        assert!(parse_edit(&obj(json!({ "skip": [] }))).is_err());
        assert!(
            parse_edit(&obj(
                json!({ "evidence": "e", "update": [{ "id": "a", "bogus": 1 }] })
            ))
            .is_err()
        );
        assert!(parse_edit(&obj(json!({ "evidence": "e", "add": [{ "title": "" }] }))).is_err());
    }
}

#[cfg(test)]
#[path = "pipeline_tools_pg_tests.rs"]
mod pg_tests;
