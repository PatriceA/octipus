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

use octipus_agent::pipeline_lanes::{
    DependencyNode, Parallel, check_dependencies, normalize_parallel, normalize_touches,
};
use octipus_agent::work_plan::{self, SyncError};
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
    'acceptance', acceptance, 'dependsOn', depends_on, 'touches', touches, 'parallel', parallel,
    'status', status, 'result', result)::text";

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
#[must_use]
pub fn normalize_acceptance(v: Option<&Value>) -> Option<Vec<String>> {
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
    /// Parallel lanes (R1): titles or ids until resolved.
    depends_on: Vec<String>,
    touches: Option<Vec<String>>,
    parallel: Parallel,
}

/// `add_items`' parse: every item is read (and may refuse the call) before
/// untitled ones are dropped, as Node's `map` then `filter`.
fn parse_items(raw: &[Value]) -> Result<Vec<NewItem>, String> {
    let mut out = Vec::new();
    for item in raw {
        let parsed = match item {
            Value::String(s) => NewItem {
                title: octipus_models::js::trim(s).to_owned(),
                detail: None,
                acceptance: None,
                depends_on: Vec::new(),
                touches: None,
                parallel: Parallel::Auto,
            },
            other => {
                let field = |k: &str| other.get(k).filter(|v| !v.is_null());
                // `rec.dependsOn !== undefined`: an explicit null is refused too.
                let depends_on = match other.get("dependsOn") {
                    None => Vec::new(),
                    Some(Value::Array(a)) if a.iter().all(Value::is_string) => a
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                    Some(_) => {
                        return Err("dependsOn must be an array of item ids or titles".into());
                    }
                };
                NewItem {
                    title: octipus_models::js::trim(
                        &field("title").map(js_string).unwrap_or_default(),
                    )
                    .to_owned(),
                    detail: field("detail").map(js_string),
                    acceptance: normalize_acceptance(field("acceptance")),
                    depends_on,
                    touches: normalize_touches(other.get("touches"))?,
                    parallel: normalize_parallel(other.get("parallel"))?,
                }
            }
        };
        if !parsed.title.is_empty() {
            out.push(parsed);
        }
    }
    Ok(out)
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

/// `syncWorkPlan`, in the transaction of the write it mirrors.
async fn sync_work_plan(conn: &mut PgConnection, pipeline_id: &str) -> Result<(), ToolError> {
    work_plan::sync_work_plan(conn, pipeline_id)
        .await
        .map_err(|e| match e {
            SyncError::Db(e) => failed(&e),
            SyncError::Invalid(m) => ToolError::Failed(m),
        })
}

/// #48: `update_item`'s `dependsOn`: each entry an item id or exact title
/// of this plan; the whole plan must stay free of cycles.
fn item_dependencies(items: &[Value], id: &str, raw: &Value) -> Result<Vec<String>, String> {
    let Some(list) = raw.as_array() else {
        return Err("dependsOn must be an array of item ids or titles".into());
    };
    let mut deps: Vec<String> = Vec::new();
    for r in list {
        let r = r
            .as_str()
            .ok_or("dependsOn must be an array of item ids or titles")?;
        let hit = items
            .iter()
            .find(|i| i["id"].as_str() == Some(r))
            .or_else(|| items.iter().find(|i| i["title"].as_str() == Some(r)))
            .and_then(|i| i["id"].as_str())
            .ok_or_else(|| {
                format!("Unknown dependsOn reference \"{r}\": name an existing item id or title")
            })?;
        if !deps.iter().any(|d| d == hit) {
            deps.push(hit.to_owned());
        }
    }
    let rows: Vec<(String, String, Vec<String>)> = items
        .iter()
        .map(|i| {
            let iid = i["id"].as_str().unwrap_or_default().to_owned();
            let d = if iid == id {
                deps.clone()
            } else {
                i["dependsOn"]
                    .as_array()
                    .map(|d| {
                        d.iter()
                            .filter_map(|x| x.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            (iid, i["title"].as_str().unwrap_or_default().to_owned(), d)
        })
        .collect();
    let nodes: Vec<DependencyNode<'_>> = rows
        .iter()
        .map(|(i, t, d)| (i.as_str(), t.as_str(), d.as_slice()))
        .collect();
    check_dependencies(&nodes)?;
    Ok(deps)
}

/// #48: why `splitOf` cannot name `parent`: it must be an open item of the
/// plan, and none of the split items may depend on it.
fn split_refusal(existing: &[Value], depends: &[Vec<String>], parent: &str) -> Option<String> {
    let open = existing.iter().any(|i| {
        i["id"].as_str() == Some(parent)
            && matches!(i["status"].as_str(), Some("pending" | "running"))
    });
    if !open {
        return Some(format!(
            "splitOf must name an open item of this plan, not {parent}"
        ));
    }
    depends
        .iter()
        .flatten()
        .any(|d| d == parent)
        .then(|| "A split item cannot depend on the item it splits.".to_owned())
}

/// `add_items`' `dependsOn` resolution: a reference is an existing item's
/// id, else the exact title of the first item of this batch, else of an
/// existing item; then `checkDependencies` over the plan with the new rows.
fn resolve_depends(
    existing: &[Value],
    fresh: &[NewItem],
    ids: &[String],
) -> Result<Vec<Vec<String>>, String> {
    let str_of = |i: &Value, k: &str| i[k].as_str().unwrap_or_default().to_owned();
    let resolve = |r: &str| -> Option<String> {
        existing
            .iter()
            .find(|i| i["id"].as_str() == Some(r))
            .map(|i| str_of(i, "id"))
            .or_else(|| {
                fresh
                    .iter()
                    .position(|i| i.title == r)
                    .map(|n| ids[n].clone())
            })
            .or_else(|| {
                existing
                    .iter()
                    .find(|i| i["title"].as_str() == Some(r))
                    .map(|i| str_of(i, "id"))
            })
    };
    let depends = fresh
        .iter()
        .map(|item| {
            item.depends_on
                .iter()
                .map(|r| {
                    resolve(r).ok_or_else(|| {
                        format!(
                            "Unknown dependsOn reference \"{r}\" on item \"{}\": name an existing item id or a title in this batch",
                            item.title
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let old: Vec<(String, String, Vec<String>)> = existing
        .iter()
        .map(|i| {
            let deps = i["dependsOn"]
                .as_array()
                .map(|d| {
                    d.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            (str_of(i, "id"), str_of(i, "title"), deps)
        })
        .collect();
    let nodes: Vec<DependencyNode<'_>> = old
        .iter()
        .map(|(id, title, d)| (id.as_str(), title.as_str(), d.as_slice()))
        .chain(
            fresh
                .iter()
                .zip(ids)
                .zip(&depends)
                .map(|((i, id), d)| (id.as_str(), i.title.as_str(), d.as_slice())),
        )
        .collect();
    check_dependencies(&nodes)?;
    Ok(depends)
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
                "Items to append. Each is `{ \"title\": string, \"detail\"?: string, \"acceptance\"?: string[], \
                 \"dependsOn\"?: string[], \"touches\"?: string[], \"parallel\"?: \"auto\"|\"serial\" }`. \
                 `acceptance` lists what \"done\" means for the item, one checkable statement each — the QA \
                 stage must report every one as met or not met, with evidence. `dependsOn` names the items \
                 that must be merged first (an existing item id, or the exact title of an item in this \
                 batch). `touches` lists what the item changes: repository-relative paths or globs (`*` \
                 within a path segment, `**` across segments) and named shared resources (`db-schema`, \
                 `CHANGELOG`). Omitting `touches` means \"touches everything\": the item never runs beside \
                 another one. A plain string is accepted and read as the title.",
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

    #[allow(clippy::too_many_lines)]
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
        let parsed = match parse_items(raw) {
            Ok(p) => p,
            Err(e) => return Ok(json!({ "error": e })),
        };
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
        // R1: ids are assigned here so an item can depend on another of the same batch by title.
        let ids: Vec<String> = fresh
            .iter()
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect();
        let depends = match resolve_depends(&existing, &fresh, &ids) {
            Ok(d) => d,
            Err(e) => return Ok(json!({ "error": e })),
        };
        // #48: `splitOf` names the open item these items split; it then
        // waits for them. The schema is unchanged so the recorded tool
        // catalogue (Node's) stays as it is.
        let split_of = args
            .get("splitOf")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(e) = split_of.and_then(|parent| split_refusal(&existing, &depends, parent)) {
            return Ok(json!({ "error": e }));
        }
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
            .zip(ids.iter().zip(&depends))
            .map(|((i, ordinal), (id, depends_on))| {
                json!({ "id": id, "pipelineId": pipeline, "ordinal": ordinal, "title": i.title,
                    "detail": i.detail, "acceptance": i.acceptance, "dependsOn": depends_on,
                    "touches": i.touches, "parallel": i.parallel, "createdByNodeKey": ctx.node_key })
            })
            .collect();
        // `assertNoCredentialTemplates` on what the rows hand on (the node
        // key comes from the context, not the arguments the middleware
        // checked). Titles, details and acceptance are prose that may quote
        // the syntax (known issue #83).
        let handed_on: Vec<Value> = rows
            .iter()
            .map(|r| {
                json!([
                    r["dependsOn"],
                    r["touches"],
                    r["parallel"],
                    r["createdByNodeKey"]
                ])
            })
            .collect();
        if credential_template(&Value::Array(handed_on)) {
            return Err(ToolError::Failed(CREDENTIAL_REFUSAL.into()));
        }
        // `if (beforeItemId)`: an empty id appends like an absent one.
        let before = args
            .get("beforeItemId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let created = self.insert(pipeline, &rows, before).await?;
        tracing::info!(pipeline, added = created.len(), "Plan items appended");
        let mut out = json!({ "added": created.len() });
        if let Some(parent) = split_of {
            let added =
                octipus_agent::pipeline_sched::add_dependencies(&self.db, pipeline, parent, &ids)
                    .await
                    .map_err(|e| failed(&e))?;
            out["splitOf"] = json!(parent);
            out["parentDependsOn"] = json!(added);
        }
        if duplicates > 0 {
            out["duplicates"] = json!(duplicates);
        }
        out["items"] = json!(created);
        Ok(out)
    }

    /// `addPlanItems`: insert, renumber around `before` when given, sync.
    async fn insert(
        &self,
        pipeline: &str,
        rows: &[Value],
        before: Option<&str>,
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
            "INSERT INTO plan_items (id, pipeline_id, ordinal, title, detail, acceptance, depends_on, touches,
                    parallel, created_by_node_key)
             SELECT (r->>'id')::uuid, (r->>'pipelineId')::uuid, (r->>'ordinal')::int, r->>'title', r->>'detail',
                    nullif(r->'acceptance', 'null'::jsonb), r->'dependsOn', nullif(r->'touches', 'null'::jsonb),
                    r->>'parallel', r->>'createdByNodeKey'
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
                    if i["dependsOn"].as_array().is_some_and(|d| !d.is_empty()) {
                        out["dependsOn"] = i["dependsOn"].clone();
                    }
                    out["touches"] = i["touches"].clone();
                    out["parallel"] = i["parallel"].clone();
                    out["status"] = i["status"].clone();
                    out
                })
                .collect(),
        ))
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
        // #48: a stage may change an item's dependencies (a parent or a gate
        // waiting for split-off work), cycle-checked against the plan.
        let depends = match args.get("dependsOn") {
            None => None,
            Some(v) => match item_dependencies(&items, &id, v) {
                Ok(d) => Some(d),
                Err(e) => return Ok(json!({ "error": e })),
            },
        };
        if title.is_none() && detail.is_none() && status.is_none() && depends.is_none() {
            return Ok(json!({ "error": "Nothing to update." }));
        }
        // Title and detail are prose that may quote the vault syntax (known
        // issue #83): nothing here is interpolated or handed to a tool.
        let mut tx = self.db.begin().await.map_err(|e| failed(&e))?;
        let row: Option<String> = sqlx::query_scalar(
            "UPDATE plan_items SET title = coalesce($1, title),
                detail = CASE WHEN $2::boolean THEN $3 ELSE detail END,
                status = coalesce(($4::text)::plan_item_status, status),
                depends_on = coalesce($6::jsonb, depends_on), updated_at = now()
             WHERE id = $5::uuid
             RETURNING json_build_object('id', id, 'title', title, 'status', status, 'pipelineId', pipeline_id)::text",
        )
        .bind(title)
        .bind(detail.is_some())
        .bind(detail)
        .bind(status)
        .bind(&id)
        .bind(depends.map(|d| json!(d).to_string()))
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| failed(&e))?;
        let Some(row) = row.as_deref().map(parse).transpose()? else {
            return Ok(json!({ "error": "Update failed." }));
        };
        let pipeline_of = row["pipelineId"].as_str().unwrap_or(pipeline);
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
        ])
        .unwrap();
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
