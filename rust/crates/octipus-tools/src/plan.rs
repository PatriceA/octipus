//! The `plan` tool group (`src/tools/plan/index.ts` over the plan-item part
//! of `src/db/repositories/pipeline-repository.ts`): a pipeline stage reads
//! and revises the live plan its `foreach` loop iterates.
//!
//! Every write mirrors the plan into the owning session's visible work plan
//! (`syncWorkPlan`, [`octipus_agent::work_plan::project_pipeline_plan`]) in
//! the same transaction, as Node does.
//!
//! The pipeline always comes from the caller's context, never an argument.

use std::sync::LazyLock;

use std::collections::{HashMap, HashSet};

use octipus_agent::pipeline_lanes::{LaneSpec, parse_lane_spec, validate_depends};
use octipus_agent::work_plan::{PipelineView, PlanItemView, WorkPlanState, project_pipeline_plan};
use regress::Regex;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};

use crate::middleware::{CREDENTIAL_REFUSAL, credential_template};
use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};

const ID: &str = "plan";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "Read the running pipeline's plan",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Add or update items on the running pipeline's plan",
        default_level: Level::Allow,
        dangerous: false,
    },
];

/// `normalizeAcceptance` caps a planner's checklist at this many entries.
const MAX_ACCEPTANCE: usize = 12;

const ITEM_ROW: &str =
    "json_build_object('id', id, 'ordinal', ordinal, 'title', title, 'detail', detail,
    'acceptance', acceptance, 'status', status, 'result', result)::text";

fn static_re(pattern: &str) -> Regex {
    Regex::with_flags(pattern, "i").unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

static COORDINATOR_PLAN: LazyLock<Regex> =
    LazyLock::new(|| static_re(r"(?:visible|work)[ -]?plan|update_work_plan"));
static COORDINATOR_STATUS: LazyLock<Regex> =
    LazyLock::new(|| static_re(r"\b(?:working|pending|done|blocked|skipped)\b"));

/// `coordinatorCriterion` (src/core/agent/pipeline-environment.ts): a
/// criterion only the root coordinator can satisfy.
fn coordinator_criterion(c: &str) -> bool {
    COORDINATOR_PLAN.find(c).is_some() && COORDINATOR_STATUS.find(c).is_some()
}

/// JavaScript's `String(v)` for a JSON value.
fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n
            .as_f64()
            .map_or_else(|| n.to_string(), octipus_models::js::number_to_string),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `normalizeAcceptance`: trimmed non-empty strings, at most 12.
fn normalize_acceptance(v: Option<&Value>) -> Option<Vec<String>> {
    let raw: &[Value] = match v {
        Some(Value::String(_)) => std::slice::from_ref(v?),
        Some(Value::Array(a)) => a,
        _ => &[],
    };
    let list: Vec<String> = raw
        .iter()
        .filter_map(Value::as_str)
        .map(|s| octipus_models::js::trim(s).to_owned())
        .filter(|s| !s.is_empty())
        .take(MAX_ACCEPTANCE)
        .collect();
    (!list.is_empty()).then_some(list)
}

/// `withoutDuplicates`' title key: lower case, whitespace runs folded, trimmed.
fn norm(title: &str) -> String {
    let lower = title.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut space = false;
    for c in lower.chars() {
        if octipus_models::js::js_space(c) {
            space = true;
        } else {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(c);
        }
    }
    if space {
        out.push(' ');
    }
    octipus_models::js::trim(&out).to_owned()
}

struct NewItem {
    title: String,
    detail: Option<String>,
    acceptance: Option<Vec<String>>,
    /// `dependsOn` / `touches` / `parallel` (parallel lanes, R1).
    lane: Option<LaneSpec>,
}

fn parse_items(raw: &[Value]) -> Vec<NewItem> {
    raw.iter()
        .map(|item| match item {
            Value::String(s) => NewItem {
                title: octipus_models::js::trim(s).to_owned(),
                detail: None,
                acceptance: None,
                lane: None,
            },
            other => {
                let field = |k: &str| other.get(k).filter(|v| !v.is_null());
                NewItem {
                    title: octipus_models::js::trim(
                        &field("title").map(js_string).unwrap_or_default(),
                    )
                    .to_owned(),
                    detail: field("detail").map(js_string),
                    acceptance: normalize_acceptance(field("acceptance")),
                    lane: parse_lane_spec(other).ok().flatten(),
                }
            }
        })
        .filter(|i| !i.title.is_empty())
        .collect()
}

fn failed(e: &sqlx::Error) -> ToolError {
    tracing::warn!(error = %e, "plan: query failed");
    ToolError::Failed("Plan query failed.".into())
}

fn parse(row: &str) -> Result<Value, ToolError> {
    serde_json::from_str(row).map_err(|e| ToolError::Failed(e.to_string()))
}

async fn plan_items(conn: &mut PgConnection, pipeline: &str) -> Result<Vec<Value>, ToolError> {
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {ITEM_ROW} FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal, created_at"
    )))
    .bind(pipeline)
    .fetch_all(conn)
    .await
    .map_err(|e| failed(&e))?;
    rows.iter().map(|r| parse(r)).collect()
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

fn pipeline_view(v: &Value) -> PipelineView {
    PipelineView {
        id: text(&v["id"]).unwrap_or_default(),
        status: text(&v["status"]).unwrap_or_default(),
        title: text(&v["title"]).unwrap_or_default(),
        description: text(&v["description"]),
        summary: text(&v["summary"]),
        created_at_ms: v["createdMs"].as_i64().unwrap_or_default(),
        metadata: v["metadata"].clone(),
    }
}

const PIPELINE_ROW: &str = "json_build_object('id', id, 'status', status, 'title', title,
    'description', description, 'summary', summary, 'metadata', coalesce(metadata, '{}'::jsonb),
    'sessionId', session_id, 'userId', user_id,
    'createdMs', floor(extract(epoch FROM created_at) * 1000)::bigint)::text";

/// `syncWorkPlan`: project the pipeline's plan into its session's visible
/// work plan, unless the session is in plan mode or the plan is unchanged.
async fn sync_work_plan(conn: &mut PgConnection, pipeline_id: &str) -> Result<(), ToolError> {
    let pipeline: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {PIPELINE_ROW} FROM pipelines WHERE id = $1::uuid"
    )))
    .bind(pipeline_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| failed(&e))?;
    let Some(pipeline) = pipeline.as_deref().map(parse).transpose()? else {
        return Ok(());
    };
    let session: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT context::text, metadata::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid FOR UPDATE",
    )
    .bind(pipeline["sessionId"].as_str())
    .bind(pipeline["userId"].as_str())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| failed(&e))?;
    let Some((context, metadata)) = session else {
        return Ok(());
    };
    let context = context.as_deref().map(parse).transpose()?;
    let metadata = metadata.as_deref().map(parse).transpose()?;
    if crate::truthy(context.as_ref().and_then(|c| c.get("planMode"))) {
        return Ok(());
    }
    let state = WorkPlanState::from_stored(metadata.as_ref().and_then(|m| m.get("workPlan")))
        .map_err(ToolError::Failed)?;
    let items: Vec<PlanItemView> = plan_items(conn, pipeline_id)
        .await?
        .iter()
        .map(|i| PlanItemView {
            id: text(&i["id"]).unwrap_or_default(),
            title: text(&i["title"]).unwrap_or_default(),
            detail: text(&i["detail"]),
            status: text(&i["status"]).unwrap_or_default(),
            result: text(&i["result"]),
        })
        .collect();
    let previous_id = state
        .current
        .as_ref()
        .and_then(|c| c.source_pipeline_id.as_deref())
        .filter(|id| !id.is_empty() && *id != pipeline_id);
    let previous = match previous_id {
        Some(id) => sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT {PIPELINE_ROW} FROM pipelines WHERE id::text = $1 AND session_id = $2::uuid"
        )))
        .bind(id)
        .bind(pipeline["sessionId"].as_str())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| failed(&e))?
        .as_deref()
        .map(parse)
        .transpose()?
        .map(|p| pipeline_view(&p)),
        None => None,
    };
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let Some(next) = project_pipeline_plan(
        &state,
        &pipeline_view(&pipeline),
        &items,
        previous.as_ref(),
        &now,
    )
    .map_err(ToolError::Failed)?
    else {
        return Ok(());
    };
    let next = serde_json::to_string(&next).map_err(|e| ToolError::Failed(e.to_string()))?;
    sqlx::query(
        "UPDATE sessions SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{workPlan}', $1::jsonb),
            updated_at = now() WHERE id = $2::uuid",
    )
    .bind(next)
    .bind(pipeline["sessionId"].as_str())
    .execute(conn)
    .await
    .map_err(|e| failed(&e))?;
    Ok(())
}

pub struct Plan {
    db: PgPool,
    handlers: Vec<Handler>,
}

impl Plan {
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        let mut add = parameter_schema(&[
            (
                "beforeItemId",
                "string",
                "Insert these prerequisites before an existing item in this pipeline, instead of appending after later phases.",
                false,
                None,
            ),
            (
                "items",
                "array",
                "Items to append. Each is `{ \"title\": string, \"detail\"?: string, \"acceptance\"?: string[] }`. \
                 `acceptance` lists what \"done\" means for the item, one checkable statement each — the QA \
                 stage must report every one as met or not met, with evidence. A plain string is accepted \
                 and read as the title.",
                true,
                None,
            ),
        ]);
        add["properties"]["items"]["items"] = json!({ "type": "object" });
        let mut update = parameter_schema(&[
            ("id", "string", "Plan item id (from list_items)", true, None),
            ("title", "string", "New title", false, None),
            ("detail", "string", "New detail", false, None),
            (
                "status",
                "string",
                "New status: 'pending' or 'skipped'",
                false,
                None,
            ),
        ]);
        update["properties"]["status"]["enum"] = json!(["pending", "skipped"]);
        Self {
            db,
            handlers: vec![
                Handler {
                    name: "add_items",
                    description: "Append work items to the plan of the pipeline you are running in. Use this when you are the \
                        planning step, and use it again whenever you DISCOVER work that is out of scope for the item \
                        you were given — the loop picks up appended items in the same run. Each item should be one \
                        independently completable piece of work.",
                    parameters: add,
                    permission_action: "write",
                },
                Handler {
                    name: "list_items",
                    description: "List the plan of the pipeline you are running in, with each item’s status. Use it to check \
                        what is already planned before appending something that is a duplicate.",
                    parameters: parameter_schema(&[]),
                    permission_action: "read",
                },
                Handler {
                    name: "update_item",
                    description: "Change one plan item — its title, its detail, or its status. Mark an item `skipped` when it \
                        turns out to be unnecessary; do NOT mark an item `done` yourself, the pipeline does that when \
                        the item has actually been carried through the loop.",
                    parameters: update,
                    permission_action: "write",
                },
            ],
        }
    }

    async fn add_items(
        &self,
        pipeline: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let raw: &[Value] = args
            .get("items")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        if let Some(e) = raw.iter().find_map(|i| parse_lane_spec(i).err()) {
            return Ok(json!({ "error": e }));
        }
        let parsed = parse_items(raw);
        if parsed.is_empty() {
            return Ok(json!({ "error": "No items with a title were provided." }));
        }
        if let Some(c) = parsed
            .iter()
            .flat_map(|i| i.acceptance.iter().flatten())
            .find(|c| coordinator_criterion(c))
        {
            return Ok(
                json!({ "error": format!("Coordinator-only acceptance criterion: {c}. Ask the coordinator to update the visible plan; item acceptance must describe work the stage can verify.") }),
            );
        }
        let mut conn = self.db.acquire().await.map_err(|e| failed(&e))?;
        let existing = plan_items(&mut conn, pipeline).await?;
        drop(conn);
        let mut seen: Vec<String> = existing
            .iter()
            .map(|i| norm(i["title"].as_str().unwrap_or_default()))
            .collect();
        let total = parsed.len();
        let fresh: Vec<NewItem> = parsed
            .into_iter()
            .filter(|i| {
                let key = norm(&i.title);
                let new = !seen.contains(&key);
                if new {
                    seen.push(key);
                }
                new
            })
            .collect();
        let duplicates = total - fresh.len();
        if fresh.is_empty() {
            return Ok(json!({ "added": 0, "duplicates": duplicates, "items": [] }));
        }
        let lanes = match self.resolve_lanes(pipeline, &existing, &fresh).await? {
            Ok(l) => l,
            Err(e) => return Ok(json!({ "error": e })),
        };
        // `nextPlanOrdinal` reads the plan again.
        let mut conn = self.db.acquire().await.map_err(|e| failed(&e))?;
        let start = plan_items(&mut conn, pipeline)
            .await?
            .iter()
            .filter_map(|i| i["ordinal"].as_i64())
            .fold(-1, i64::max)
            + 1;
        drop(conn);
        let rows: Vec<Value> = fresh
            .iter()
            .zip(start..)
            .map(|(i, ordinal)| {
                json!({ "pipelineId": pipeline, "ordinal": ordinal, "title": i.title,
                    "detail": i.detail, "acceptance": i.acceptance, "createdByNodeKey": ctx.node_key })
            })
            .collect();
        // `assertNoCredentialTemplates` on the rows (the node key comes from
        // the context, not the arguments the middleware checked).
        if credential_template(&Value::Array(rows.clone())) {
            return Err(ToolError::Failed(CREDENTIAL_REFUSAL.into()));
        }
        // `if (beforeItemId)`: an empty id appends like an absent one.
        let before = args
            .get("beforeItemId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let created = self.insert(pipeline, &rows, before, &lanes).await?;
        tracing::info!(pipeline, added = created.len(), "Plan items appended");
        let mut out = json!({ "added": created.len() });
        if duplicates > 0 {
            out["duplicates"] = json!(duplicates);
        }
        out["items"] = json!(created);
        Ok(out)
    }

    /// Resolve each new item's `dependsOn` (an existing item's id or title,
    /// or the title of another item in this call) and refuse unknown ids and
    /// cycles. Returns `(index in fresh, spec)`; a new item's reference is
    /// kept as `new:<index>` until the rows exist.
    async fn resolve_lanes(
        &self,
        pipeline: &str,
        existing: &[Value],
        fresh: &[NewItem],
    ) -> Result<Result<Vec<(usize, LaneSpec)>, String>, ToolError> {
        if fresh.iter().all(|i| i.lane.is_none()) {
            return Ok(Ok(Vec::new()));
        }
        let mut by_ref: HashMap<String, String> = HashMap::new();
        for i in existing {
            if let Some(id) = i["id"].as_str() {
                by_ref.insert(id.to_owned(), id.to_owned());
                by_ref.insert(norm(i["title"].as_str().unwrap_or_default()), id.to_owned());
            }
        }
        for (n, i) in fresh.iter().enumerate() {
            by_ref.insert(norm(&i.title), format!("new:{n}"));
        }
        let mut specs = self.item_lanes(pipeline).await?;
        let mut out = Vec::new();
        for (n, i) in fresh.iter().enumerate() {
            let Some(mut spec) = i.lane.clone() else {
                continue;
            };
            for d in &mut spec.depends_on {
                match by_ref.get(d.as_str()).or_else(|| by_ref.get(&norm(d))) {
                    Some(id) => d.clone_from(id),
                    None => return Ok(Err(format!("Unknown dependsOn item id: {d}"))),
                }
            }
            specs.insert(format!("new:{n}"), spec.clone());
            out.push((n, spec));
        }
        let known: HashSet<String> = by_ref.into_values().collect();
        Ok(validate_depends(&specs, &known).map(|()| out))
    }

    /// `pipelines.metadata.itemLanes`.
    async fn item_lanes(&self, pipeline: &str) -> Result<HashMap<String, LaneSpec>, ToolError> {
        let lanes: Option<String> = sqlx::query_scalar(
            "SELECT (metadata->'itemLanes')::text FROM pipelines WHERE id = $1::uuid",
        )
        .bind(pipeline)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| failed(&e))?
        .flatten();
        Ok(lanes
            .as_deref()
            .and_then(|l| serde_json::from_str::<HashMap<String, Value>>(l).ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, v)| serde_json::from_value(v).ok().map(|l| (k, l)))
            .collect())
    }

    /// `addPlanItems`: insert, renumber around `before` when given, sync.
    async fn insert(
        &self,
        pipeline: &str,
        rows: &[Value],
        before: Option<&str>,
        lanes: &[(usize, LaneSpec)],
    ) -> Result<Vec<Value>, ToolError> {
        let mut tx = self.db.begin().await.map_err(|e| failed(&e))?;
        let mut existing = Vec::new();
        if let Some(before) = before {
            sqlx::query("SELECT 1 FROM pipelines WHERE id = $1::uuid FOR UPDATE")
                .bind(pipeline)
                .execute(&mut *tx)
                .await
                .map_err(|e| failed(&e))?;
            existing = sqlx::query_scalar::<_, String>(
                "SELECT id::text FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal",
            )
            .bind(pipeline)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| failed(&e))?;
            if !existing.iter().any(|id| id == before) {
                return Err(ToolError::Failed(format!(
                    "Unknown insertion target: {before}"
                )));
            }
        }
        let created: Vec<String> = sqlx::query_scalar(
            "INSERT INTO plan_items (pipeline_id, ordinal, title, detail, acceptance, created_by_node_key)
             SELECT (r->>'pipelineId')::uuid, (r->>'ordinal')::int, r->>'title', r->>'detail',
                    nullif(r->'acceptance', 'null'::jsonb), r->>'createdByNodeKey'
             FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY AS t(r, n) ORDER BY n
             RETURNING json_build_object('id', id, 'ordinal', ordinal, 'title', title)::text",
        )
        .bind(Value::Array(rows.to_vec()).to_string())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| failed(&e))?;
        let mut created = created
            .iter()
            .map(|r| parse(r))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(before) = before {
            let at = existing
                .iter()
                .position(|id| id == before)
                .unwrap_or_default();
            let new_ids: Vec<String> = created
                .iter()
                .map(|c| c["id"].as_str().unwrap_or_default().to_owned())
                .collect();
            existing.splice(at..at, new_ids);
            for (ordinal, id) in existing.iter().enumerate() {
                sqlx::query("UPDATE plan_items SET ordinal = $1 WHERE id = $2::uuid")
                    .bind(i32::try_from(ordinal).unwrap_or(i32::MAX))
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| failed(&e))?;
            }
            for c in &mut created {
                let id = c["id"].as_str().unwrap_or_default();
                c["ordinal"] = json!(existing.iter().position(|e| e == id));
            }
        }
        if !lanes.is_empty() {
            let id_of = |r: &str| {
                r.strip_prefix("new:")
                    .and_then(|n| n.parse::<usize>().ok())
                    .and_then(|n| created.get(n))
                    .and_then(|c| c["id"].as_str())
                    .map_or_else(|| r.to_owned(), str::to_owned)
            };
            let entries: Map<String, Value> = lanes
                .iter()
                .filter_map(|(n, spec)| {
                    let mut spec = spec.clone();
                    for d in &mut spec.depends_on {
                        *d = id_of(d);
                    }
                    let id = created.get(*n)?["id"].as_str()?.to_owned();
                    Some((id, serde_json::to_value(spec).ok()?))
                })
                .collect();
            sqlx::query(
                "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{itemLanes}',
                    COALESCE(metadata->'itemLanes', '{}'::jsonb) || $2::jsonb)
                  WHERE id = $1::uuid",
            )
            .bind(pipeline)
            .bind(Value::Object(entries).to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| failed(&e))?;
        }
        sync_work_plan(&mut tx, pipeline).await?;
        tx.commit().await.map_err(|e| failed(&e))?;
        Ok(created)
    }

    async fn list_items(&self, pipeline: &str) -> Result<Value, ToolError> {
        let mut conn = self.db.acquire().await.map_err(|e| failed(&e))?;
        let items = plan_items(&mut conn, pipeline).await?;
        Ok(Value::Array(
            items
                .iter()
                .map(|i| {
                    let mut out = json!({ "id": i["id"], "ordinal": i["ordinal"], "title": i["title"], "detail": i["detail"] });
                    // `i.acceptance?.length` is truthy.
                    let listed = match &i["acceptance"] {
                        Value::Array(a) => !a.is_empty(),
                        Value::String(s) => !s.is_empty(),
                        _ => false,
                    };
                    if listed {
                        out["acceptance"] = i["acceptance"].clone();
                    }
                    out["status"] = i["status"].clone();
                    out
                })
                .collect(),
        ))
    }

    /// `update_item`'s lane fields: only the ones given change; the merged
    /// dependencies must name items of this plan and stay acyclic.
    async fn lane_patch(
        &self,
        pipeline: &str,
        id: &str,
        args: &Map<String, Value>,
        items: &[Value],
    ) -> Result<Result<Option<Value>, String>, ToolError> {
        let spec = match parse_lane_spec(&Value::Object(args.clone())) {
            Ok(Some(spec)) => spec,
            Ok(None) => return Ok(Ok(None)),
            Err(e) => return Ok(Err(e)),
        };
        let given = |k: &str| args.get(k).is_some_and(|v| !v.is_null());
        let mut specs = self.item_lanes(pipeline).await?;
        let mut merged = specs.get(id).cloned().unwrap_or_default();
        let mut patch = Map::new();
        if given("dependsOn") {
            merged.depends_on.clone_from(&spec.depends_on);
            patch.insert("dependsOn".into(), json!(spec.depends_on));
        }
        if given("touches") {
            merged.touches.clone_from(&spec.touches);
            patch.insert("touches".into(), json!(spec.touches));
        }
        if given("parallel") {
            merged.parallel = spec.parallel;
            patch.insert("parallel".into(), json!(spec.parallel));
        }
        specs.insert(id.to_owned(), merged);
        let known: HashSet<String> = items
            .iter()
            .filter_map(|i| i["id"].as_str().map(str::to_owned))
            .collect();
        Ok(validate_depends(&specs, &known).map(|()| Some(Value::Object(patch))))
    }

    async fn update_item(
        &self,
        pipeline: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, ToolError> {
        let id = args.get("id").map(js_string).unwrap_or_default();
        let mut conn = self.db.acquire().await.map_err(|e| failed(&e))?;
        let items = plan_items(&mut conn, pipeline).await?;
        drop(conn);
        // Scope check: an id from another pipeline must not resolve here.
        let Some(item) = items.iter().find(|i| i["id"].as_str() == Some(id.as_str())) else {
            return Ok(json!({ "error": format!("No plan item '{id}' on this pipeline.") }));
        };
        // A settled item stays settled; `done`/`failed` are the pipeline's.
        if let Some(s @ ("done" | "failed")) = item["status"].as_str() {
            return Ok(
                json!({ "error": format!("Plan item '{id}' is already {s} and cannot be reopened.") }),
            );
        }
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .map(octipus_models::js::trim)
            .filter(|t| !t.is_empty());
        let detail = args.get("detail").and_then(Value::as_str);
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "pending" | "skipped"));
        let lane_patch = match self.lane_patch(pipeline, &id, args, &items).await? {
            Ok(p) => p,
            Err(e) => return Ok(json!({ "error": e })),
        };
        if title.is_none() && detail.is_none() && status.is_none() && lane_patch.is_none() {
            return Ok(json!({ "error": "Nothing to update." }));
        }
        if credential_template(&json!({ "title": title, "detail": detail })) {
            return Err(ToolError::Failed(CREDENTIAL_REFUSAL.into()));
        }
        let mut tx = self.db.begin().await.map_err(|e| failed(&e))?;
        let row: Option<String> = sqlx::query_scalar(
            "UPDATE plan_items SET title = coalesce($1, title),
                detail = CASE WHEN $2::boolean THEN $3 ELSE detail END,
                status = coalesce(($4::text)::plan_item_status, status), updated_at = now()
             WHERE id = $5::uuid
             RETURNING json_build_object('id', id, 'title', title, 'status', status, 'pipelineId', pipeline_id)::text",
        )
        .bind(title)
        .bind(detail.is_some())
        .bind(detail)
        .bind(status)
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| failed(&e))?;
        let Some(row) = row.as_deref().map(parse).transpose()? else {
            return Ok(json!({ "error": "Update failed." }));
        };
        let pipeline_of = row["pipelineId"].as_str().unwrap_or(pipeline);
        if let Some(patch) = lane_patch {
            sqlx::query(
                "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{itemLanes}',
                    COALESCE(metadata->'itemLanes', '{}'::jsonb) || jsonb_build_object($2::text,
                      COALESCE(metadata->'itemLanes'->$2::text, '{}'::jsonb) || $3::jsonb))
                  WHERE id = $1::uuid",
            )
            .bind(pipeline_of)
            .bind(&id)
            .bind(patch.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| failed(&e))?;
        }
        if matches!(row["status"].as_str(), Some("done" | "skipped")) {
            // `clearSettledEnvironmentBlock`.
            sqlx::query(
                "UPDATE pipelines SET metadata = metadata - 'environmentBlock'
                 WHERE id = $1::uuid AND metadata ? 'environmentBlock'
                   AND EXISTS (SELECT 1 FROM plan_items WHERE plan_items.pipeline_id = pipelines.id
                     AND plan_items.id::text = pipelines.metadata->'environmentBlock'->>'itemId'
                     AND plan_items.status IN ('done', 'skipped'))",
            )
            .bind(pipeline_of)
            .execute(&mut *tx)
            .await
            .map_err(|e| failed(&e))?;
        }
        sync_work_plan(&mut tx, pipeline_of).await?;
        tx.commit().await.map_err(|e| failed(&e))?;
        Ok(json!({ "id": row["id"], "title": row["title"], "status": row["status"] }))
    }

    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let pipeline = ctx.pipeline_id.as_deref().filter(|p| !p.is_empty());
        let refuse = |what: &str| {
            Ok(
                json!({ "error": format!("Not running inside a pipeline — there is no plan to {what}.") }),
            )
        };
        // A pipeline id that is not a uuid cannot name a row (Node's query
        // would throw on the cast).
        let pipeline = match pipeline {
            Some(p) if !crate::profiles::is_uuid(p) => {
                return Err(ToolError::Failed("Plan query failed.".into()));
            }
            p => p,
        };
        match (name, pipeline) {
            ("add_items", None) => refuse("add to"),
            ("list_items", None) => refuse("read"),
            ("update_item", None) => refuse("update"),
            ("add_items", Some(p)) => self.add_items(p, args, ctx).await,
            ("list_items", Some(p)) => self.list_items(p).await,
            ("update_item", Some(p)) => self.update_item(p, args).await,
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}

impl ToolGroup for Plan {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.run_async(name, args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_titles_fold_case_and_whitespace() {
        assert_eq!(
            norm("  Member\t time_entries  RLS "),
            "member time_entries rls"
        );
    }

    #[test]
    fn items_parse_like_node() {
        let items = parse_items(&[
            json!("  a  "),
            json!({ "title": 5, "detail": 1, "acceptance": [" x ", "", 3] }),
            json!({ "title": ["p", null, 2] }),
            json!({ "title": {} }),
            json!({ "title": "   " }),
            json!(7),
        ]);
        let titles: Vec<_> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["a", "5", "p,,2", "[object Object]"]);
        assert_eq!(items[1].detail.as_deref(), Some("1"));
        assert_eq!(items[1].acceptance, Some(vec!["x".to_owned()]));
        assert_eq!(normalize_acceptance(Some(&json!("  "))), None);
        assert_eq!(
            normalize_acceptance(Some(&json!(
                (0..20).map(|i| i.to_string()).collect::<Vec<_>>()
            )))
            .map(|l| l.len()),
            Some(12)
        );
    }

    #[test]
    fn coordinator_criteria_need_a_plan_and_a_status_word() {
        assert!(coordinator_criterion("Visible plan step g12 is DONE"));
        assert!(coordinator_criterion("update_work_plan marks it working"));
        assert!(!coordinator_criterion("work plan updated"));
        assert!(!coordinator_criterion("tests are done"));
        assert!(!coordinator_criterion("workplan is undone"));
    }
}
