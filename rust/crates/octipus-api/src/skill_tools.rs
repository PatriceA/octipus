//! Root and worker tools over the skill registry and the pipeline walker:
//! `list_skills`, `get_skill`, `update_skill`, `read_skill_resource`,
//! `run_skill_script` (src/tools/skill-loader.ts, skill-runtime.ts) and
//! `create_pipeline`, `invoke_recipe`, `list_recipes`,
//! `list_pipeline_templates`, `get_pipeline_status`, `resume_pipeline`,
//! `stop_pipeline` (src/core/agent/meta-tools.ts, pipeline-tools.ts). Each
//! runs the route handler the REST API runs, as the calling user.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as AxPath, RawQuery, State};
use serde_json::{Value, json};

use crate::AppState;
use crate::pipeline::{Credential, Failure, Principal, Reply, User, Workspace};
use crate::routes::pipelines::{self, NodeBody};
use crate::routes::skill_registry::is_external;
use crate::routes::skills;
use crate::swarm_host::{Caller, skill_line};

const HEADING: &str = "Available skills (call `get_skill` with the id to load the full spec):";

/// The caller as the REST handlers see them.
fn principal(c: &Caller) -> Principal {
    Principal {
        user: Some(User {
            id: c.user_id.clone(),
            username: c.user_id.clone(),
            is_admin: false,
            scopes: Vec::new(),
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: c.workspace_id.clone().map(|id| Workspace::Personal { id }),
    }
}

/// A handler's `{ error }` reply is the tool's failure.
fn reply(r: Result<Reply, Failure>) -> Result<Value, String> {
    let r = r.map_err(|e| e.to_string())?;
    let body = r.body().clone();
    match body.get("error").and_then(Value::as_str) {
        Some(e) => Err(match body.get("available") {
            Some(a) => format!("{e}. Available: {a}"),
            None => e.to_owned(),
        }),
        None => Ok(body),
    }
}

/// `buildPromptFragment`: one skill's full text.
fn fragment(skill: &Value) -> String {
    let name = skill["name"].as_str().unwrap_or_default();
    if let Some(c) = skill["content"]
        .as_str()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        return format!("## {name}\n\n{c}");
    }
    let mut out = format!(
        "## {name}\n{}",
        skill["description"].as_str().unwrap_or_default()
    );
    let list = |key: &str| -> Vec<&str> {
        skill[key]
            .as_array()
            .map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).collect())
    };
    for (key, label, sep) in [
        ("principles", "Principles", " | "),
        ("bestPractices", "Best Practices", " | "),
        ("antiPatterns", "Avoid", " | "),
        ("frameworks", "Frameworks", ", "),
    ] {
        let items = list(key);
        if !items.is_empty() {
            let _ = write!(out, "\n\n**{label}:** {}", items.join(sep));
        }
    }
    out
}

/// `cliSkillIndex`'s body: the role's active assignments (minus the CLI's own
/// `native` ones) as `buildPromptSummary`; empty when it has none.
pub(crate) async fn role_skill_index(
    state: &AppState,
    user: &str,
    role: &str,
    native: Option<&str>,
) -> Result<String, String> {
    let snap = skills::snapshot(state).await.map_err(|e| e.to_string())?;
    let mut names = vec![role.to_owned()];
    let canonical = octipus_agent::swarm::canonical_topic(role);
    if canonical != role {
        names.push(canonical.to_owned());
    }
    let raw: Vec<String> = sqlx::query_scalar(
        "SELECT skill_id FROM skill_topic_assignments WHERE topic = ANY($1) AND is_active",
    )
    .bind(&names)
    .fetch_all(state.db().map_err(|e| e.to_string())?)
    .await
    .map_err(|e| e.to_string())?;
    let mut ids: Vec<&str> = raw
        .iter()
        .map(|i| snap.canonical_id(i))
        .filter(|id| native.is_none_or(|p| !id.starts_with(p)))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(String::new());
    }
    let found = skills::get_by_ids(state, &snap, &ids, Some(user))
        .await
        .map_err(|e| e.to_string())?;
    if found.is_empty() {
        return Ok(String::new());
    }
    let lines = found.iter().map(|s| {
        skill_line(
            s["id"].as_str().unwrap_or_default(),
            s["name"].as_str().unwrap_or_default(),
            s["description"].as_str().unwrap_or_default(),
        )
    });
    Ok(format!(
        "{HEADING}\n{}",
        lines.collect::<Vec<_>>().join("\n")
    ))
}

/// `resolveSkillResource` + `readSkillResource`: a relative path inside the
/// skill's directory bundle; a directory lists, a text file reads.
fn read_resource(root: &Path, resource: &str) -> Result<Value, String> {
    let hidden = Path::new(resource)
        .components()
        .any(|c| matches!(c, Component::Normal(p) if p.to_string_lossy().starts_with('.')));
    if Path::new(resource).is_absolute() || hidden || resource.contains("..") {
        return Err("Use a relative skill path without hidden files or parent traversal.".into());
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let path = root
        .join(resource)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !path.starts_with(&root) {
        return Err("Path is outside the skill bundle.".into());
    }
    let info = std::fs::metadata(&path).map_err(|e| e.to_string())?;
    if info.is_dir() {
        let mut entries: Vec<(String, bool)> = std::fs::read_dir(&path)
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    e.path().is_dir(),
                )
            })
            .filter(|(n, _)| !n.starts_with('.'))
            .collect();
        entries.sort();
        let truncated = entries.len() > 1000;
        entries.truncate(1000);
        let entries: Vec<Value> = entries
            .into_iter()
            .map(|(n, d)| json!({ "name": n, "directory": d }))
            .collect();
        return Ok(json!({ "path": resource, "entries": entries, "truncated": truncated }));
    }
    if !info.is_file() || info.len() > 256 * 1024 {
        return Err("Skill resource must be a text file of at most 256 KiB.".into());
    }
    let content = String::from_utf8(std::fs::read(&path).map_err(|e| e.to_string())?)
        .map_err(|_| "Binary skill resources cannot be read as text.".to_owned())?;
    if content.contains('\0') {
        return Err("Binary skill resources cannot be read as text.".into());
    }
    Ok(json!({ "path": resource, "content": content }))
}

fn text(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// A pipeline of this session, owner and workspace (`Pipeline not found in this session`).
async fn own_pipeline(c: &Caller, args: &Value) -> Result<String, String> {
    let id = text(args, "id").ok_or("id must be a pipeline handle")?;
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pipelines WHERE id::text = $1 AND user_id::text = $2
           AND session_id::text = $3 AND workspace_id::text IS NOT DISTINCT FROM $4)",
    )
    .bind(&id)
    .bind(&c.user_id)
    .bind(&c.session_id)
    .bind(c.workspace_id.as_deref())
    .fetch_one(&c.db)
    .await
    .map_err(|e| e.to_string())?;
    found
        .then_some(id)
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
            let name = t["name"].as_str().unwrap_or_default();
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
                                format!(
                                    "{}:{}{star}",
                                    p["key"].as_str().unwrap_or_default(),
                                    p["inputType"].as_str().unwrap_or_default()
                                )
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

/// `create_pipeline` / `invoke_recipe`: the run starts in the caller's session.
// ponytail: the REST create path runs it (unattended, `pipeline-api-*` root
// agent): no one-shot gate, no clientRequestId replay, permissionProfile and
// maxParallelItems are not forwarded. Add them when the walker takes a root
// agent's context.
async fn create(
    c: &Caller,
    state: &Arc<AppState>,
    args: &Value,
    recipe: bool,
) -> Result<String, String> {
    let template =
        text(args, if recipe { "recipeName" } else { "templateName" }).unwrap_or_default();
    let title = text(args, "title").unwrap_or_else(|| template.clone());
    let mut body = json!({
        "templateName": template, "title": title,
        "description": args.get("description").cloned().unwrap_or(Value::Null),
    });
    if !c.session_id.is_empty() {
        body["sessionId"] = json!(c.session_id);
    }
    for key in ["maxRetries", "params"] {
        if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
            body[key] = v.clone();
        }
    }
    let bytes = Bytes::from(body.to_string());
    let done = reply(
        pipelines::create(
            State(state.clone()),
            axum::Extension(principal(c)),
            NodeBody(bytes),
        )
        .await,
    )
    .map_err(|e| format!("Pipeline could not start: {e}"))?;
    Ok(json!({
        "id": done["pipelineId"], "status": "running",
        "message": "Pipeline started. Use get_pipeline_status to monitor or collect_children to await its outcome; do not claim completion until it finishes.",
    })
    .to_string())
}

/// `listAvailableTemplates`: the pipeline templates `c` may run.
pub(crate) async fn templates(c: &Caller) -> Result<Vec<Value>, String> {
    let state = c.state.upgrade().ok_or("front shut down")?;
    let body = reply(pipelines::templates(State(state), axum::Extension(principal(c))).await)?;
    Ok(body["templates"].as_array().cloned().unwrap_or_default())
}

/// The tool named `name`, for `c`.
#[allow(clippy::too_many_lines)] // one arm per tool
pub(crate) async fn call(c: &Caller, name: &str, args: Value) -> Result<String, String> {
    let state = c.state.upgrade().ok_or("front shut down")?;
    let p = principal(c);
    match name {
        "list_skills" => {
            let snap = skills::snapshot(&state).await.map_err(|e| e.to_string())?;
            let all = skills::all_skills(&state, &snap, Some(&c.user_id)).await.map_err(|e| e.to_string())?;
            let out: Vec<Value> = all
                .iter()
                .map(|s| {
                    let d = s["description"].as_str().unwrap_or_default();
                    let d: String = d.split_whitespace().collect::<Vec<_>>().join(" ");
                    json!({ "id": s["id"], "name": s["name"], "description": d.chars().take(200).collect::<String>() })
                })
                .collect();
            Ok(Value::Array(out).to_string())
        }
        "get_skill" => {
            let id = args["skill_id"].as_str().ok_or("get_skill: 'skill_id' must be a string.")?;
            let snap = skills::snapshot(&state).await.map_err(|e| e.to_string())?;
            let skill = skills::registry_get(&state, &snap, id, Some(&c.user_id))
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Unknown skill '{id}'. Call list_skills to see available ids."))?;
            let sid = skill["id"].as_str().unwrap_or_default().to_owned();
            let mut out = fragment(&skill);
            if is_external(&sid) {
                let _ = write!(
                    out,
                    "\n\n## Octipus skill bundle access\nUse read_skill_resource with skill_id={sid:?} and a relative path to read supporting files or list directories. Do not read the external skill directory through filesystem tools.\nPackaged scripts need run_skill_script, which this backend does not run yet.\n"
                );
            } else if let Some(native) = state.native.as_ref() {
                native.skills().record_usage(state.db().map_err(|e| e.to_string())?, &[sid]);
            }
            // ponytail: no `skill_load` agent_event (session learning's patch target); add with the audience gate.
            Ok(out)
        }
        "update_skill" => {
            let id = text(&args, "skill_id").ok_or("skill_id must be a non-empty string")?;
            let mut fields = args.clone();
            fields.as_object_mut().map(|o| o.remove("skill_id"));
            let r = skills::update_skill(
                State(state.clone()),
                axum::Extension(p),
                crate::routes::DecodedParam(id),
                Bytes::from(fields.to_string()),
            )
            .await;
            reply(r).map(|v| v.to_string())
        }
        "read_skill_resource" => {
            let (Some(id), Some(path)) = (text(&args, "skill_id"), text(&args, "path")) else {
                return Err("skill_id and path must be strings.".into());
            };
            let snap = skills::snapshot(&state).await.map_err(|e| e.to_string())?;
            let skill = skills::registry_get(&state, &snap, &id, Some(&c.user_id))
                .await
                .map_err(|e| e.to_string())?
                .ok_or("Skill is not available to this user.")?;
            let source = snap
                .get(skill["id"].as_str().unwrap_or_default())
                .and_then(|s| s.sources.first())
                .map(|s| PathBuf::from(&s.path))
                .filter(|p| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("skill.md")))
                .ok_or("This skill has no directory bundle of supporting files.")?;
            let root = source.parent().map(Path::to_path_buf).unwrap_or_default();
            tokio::task::spawn_blocking(move || read_resource(&root, &path))
                .await
                .map_err(|e| e.to_string())?
                .map(|v| v.to_string())
        }
        // ponytail: the offline bubblewrap script sandbox is not ported; port
        // skills/script-runner.ts onto octipus-tools' sandbox when needed.
        "run_skill_script" => Err("run_skill_script is not available on this backend yet: the script sandbox is not ported.".into()),
        "create_pipeline" => create(c, &state, &args, false).await,
        "invoke_recipe" => create(c, &state, &args, true).await,
        "list_recipes" | "list_pipeline_templates" => {
            let body = reply(pipelines::templates(State(state.clone()), axum::Extension(p)).await)?;
            let all = body["templates"].as_array().cloned().unwrap_or_default();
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
        "get_pipeline_status" => {
            let id = own_pipeline(c, &args).await?;
            // ponytail: the REST view, not Node's compactPipelineStatus (history paging, budget, recovery records).
            let r = pipelines::get_one(State(state.clone()), axum::Extension(p), AxPath(id), RawQuery(None)).await;
            reply(r).map(|v| v.to_string())
        }
        "stop_pipeline" => {
            let id = own_pipeline(c, &args).await?;
            let r = pipelines::stop(State(state.clone()), axum::Extension(p), AxPath(id.clone())).await;
            let stopped = reply(r)?["stopped"] == true;
            Ok(json!({ "id": id, "stopped": stopped, "status": if stopped { "stopped" } else { "unchanged" }, "resumable": stopped }).to_string())
        }
        "resume_pipeline" => {
            let id = own_pipeline(c, &args).await?;
            let mut body = serde_json::Map::new();
            if let Some(v) = args.get("fromStage").filter(|v| v.is_string()) {
                body.insert("fromStage".into(), v.clone());
            }
            // ponytail: permissionProfile, tokenBudget and skipItems are not applied here; Node raised the pool after approval.
            let r = pipelines::resume(
                State(state.clone()),
                axum::Extension(p),
                AxPath(id.clone()),
                NodeBody(Bytes::from(Value::Object(body).to_string())),
            )
            .await;
            reply(r)?;
            Ok(json!({ "id": id, "status": "resuming", "message": "Resume scheduled. Check get_pipeline_status for replay approval or stage progress." }).to_string())
        }
        _ => Err(format!("Tool \"{name}\" is not available on this backend yet.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_and_resource_follow_node() {
        let s = json!({ "name": "N", "content": "  body \n", "description": "d" });
        assert_eq!(fragment(&s), "## N\n\nbody");
        let s = json!({ "name": "N", "content": "", "description": "d", "principles": ["a", "b"],
            "bestPractices": [], "antiPatterns": [], "frameworks": ["x", "y"] });
        assert_eq!(
            fragment(&s),
            "## N\nd\n\n**Principles:** a | b\n\n**Frameworks:** x, y"
        );
        let dir = std::env::temp_dir().join(format!("skill-res-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "hi").unwrap();
        assert_eq!(read_resource(&dir, "a.txt").unwrap()["content"], "hi");
        assert_eq!(
            read_resource(&dir, ".").unwrap()["entries"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(
            read_resource(&dir, "../x").is_err() && read_resource(&dir, "/etc/passwd").is_err()
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
