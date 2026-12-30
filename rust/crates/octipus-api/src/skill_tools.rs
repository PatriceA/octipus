//! Root and worker tools over the skill registry:
//! `list_skills`, `get_skill`, `update_skill`, `read_skill_resource`,
//! `run_skill_script` (src/tools/skill-loader.ts, skill-runtime.ts), each
//! running what the REST API runs, as the calling user.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use axum::body::Bytes;
use axum::extract::State;
use serde_json::{Value, json};

use crate::AppState;
use crate::pipeline::{Credential, Failure, Principal, Reply, User, Workspace};
use crate::routes::skill_registry::{self, is_external};
use crate::routes::skills;
use octipus_agent::agent_manager::AgentContext;

use crate::swarm_host::{Caller, skill_line};
use crate::turn_tools::AgentRef;

const HEADING: &str = "Available skills (call `get_skill` with the id to load the full spec):";

/// The caller as the REST handlers see them: a member of the shared space the
/// turn runs in (its role), else the personal workspace.
pub(crate) async fn principal(c: &Caller) -> Principal {
    let ws = c.workspace_id.as_deref();
    member(&c.db, &c.user_id, ws).await.unwrap_or_else(|err| {
        tracing::error!(%err, "The caller's workspace cannot be read; the call gets none");
        Principal {
            user: Some(user(&c.user_id)),
            workspace: None,
        }
    })
}

fn user(id: &str) -> User {
    User {
        id: id.to_owned(),
        username: id.to_owned(),
        is_admin: false,
        scopes: Vec::new(),
        credential: Credential::ApiToken,
        actor_user_id: None,
    }
}

/// [`principal`] of the user `id` in the workspace `ws`.
///
/// # Errors
/// A failed query.
pub(crate) async fn member(
    db: &sqlx::PgPool,
    id: &str,
    ws: Option<&str>,
) -> Result<Principal, sqlx::Error> {
    let user = user(id);
    let Some(ws) = ws.map(str::to_owned) else {
        return Ok(Principal {
            user: Some(user),
            workspace: None,
        });
    };
    let shared: Option<(bool, Option<String>)> = sqlx::query_as(
        "SELECT w.archived_at IS NOT NULL,
                (SELECT m.role FROM workspace_members m WHERE m.workspace_id = w.id
                  AND m.user_id::text = $2 LIMIT 1)
           FROM workspaces w WHERE w.id::text = $1 AND w.kind = 'shared'",
    )
    .bind(&ws)
    .bind(id)
    .fetch_optional(db)
    .await?;
    let workspace = match shared {
        // A shared space whose membership is gone gets no workspace at all.
        Some((_, None)) => None,
        Some((archived, Some(role))) => Some(Workspace::Shared {
            id: ws,
            role,
            archived,
        }),
        None => Some(Workspace::Personal { id: ws }),
    };
    Ok(Principal {
        user: Some(user),
        workspace,
    })
}

/// The calling agent's context (role, `content_storage_off`); a root is the
/// session's live root agent.
pub(crate) fn agent(c: &Caller, state: &AppState) -> Option<AgentContext> {
    let manager = crate::agent_host::live_manager(state)?;
    match &c.parent {
        AgentRef::Fixed(id) => manager.get(id).map(|h| h.context()),
        AgentRef::RootOf(session) => manager
            .get_by_session(session)
            .into_iter()
            .map(|h| h.context())
            .find(|a| a.root && !a.status.is_terminal()),
    }
}

/// A handler's `{ error }` reply is the tool's failure.
pub(crate) fn reply(r: Result<Reply, Failure>) -> Result<Value, String> {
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

/// The full text of `skill` as an agent gets it, with the way to the files of
/// a mounted one.
pub(crate) fn full_text(skill: &Value) -> String {
    let mut out = fragment(skill);
    let id = skill["id"].as_str().unwrap_or_default();
    if is_external(id) {
        let _ = write!(
            out,
            "\n\n## Octipus skill bundle access\nUse read_skill_resource with skill_id={id:?} and a relative path to read supporting files or list directories. Do not read the external skill directory through filesystem tools.\nPackaged scripts need run_skill_script, which this backend does not run yet.\n"
        );
    }
    out
}

/// The skills actively assigned to `role` (under its own or its lane's name),
/// canonical and sorted (`fetchActiveSkillIdsForTopic`).
pub(crate) async fn assigned_ids(
    state: &AppState,
    snap: &skill_registry::Snapshot,
    role: &str,
) -> Result<Vec<String>, String> {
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
    let mut ids: Vec<String> = raw
        .iter()
        .map(|i| snap.canonical_id(i).to_owned())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// `recordSkillLoad`: a `skill_load` action event, which session learning
/// reads to know which learned skills a session used. Not without a session or
/// where content storage is off; a failed write is logged, never thrown.
async fn record_skill_load(c: &Caller, state: &AppState, skill_id: &str) {
    let Some(a) = agent(c, state) else { return };
    if c.session_id.is_empty() || a.content_storage_off {
        return;
    }
    if let Err(err) = sqlx::query(
        "INSERT INTO agent_events (agent_id, session_id, user_id, workspace_id, type, data)
         VALUES ($1, $2, $3, $4::uuid, 'action', $5::jsonb)",
    )
    .bind(&a.id)
    .bind(&c.session_id)
    .bind(&c.user_id)
    .bind(&c.workspace_id)
    .bind(json!({ "type": "skill_load", "skillId": skill_id }).to_string())
    .execute(&c.db)
    .await
    {
        tracing::warn!(%err, skill_id, "Could not record a skill load for session learning");
    }
}

/// `cliSkillIndex`'s body: the role's active assignments (minus the CLI's own
/// `native` ones) as `buildPromptSummary`, for a run in the workspace `ws`;
/// empty when it has none.
pub(crate) async fn role_skill_index(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    role: &str,
    native: Option<&str>,
) -> Result<String, String> {
    let snap = skills::snapshot(state).await.map_err(|e| e.to_string())?;
    let assigned = assigned_ids(state, &snap, role).await?;
    let ids: Vec<&str> = assigned
        .iter()
        .map(String::as_str)
        .filter(|id| native.is_none_or(|p| !id.starts_with(p)))
        .collect();
    if ids.is_empty() {
        return Ok(String::new());
    }
    let found = skills::get_by_ids(state, &snap, &ids, Some(user), ws)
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

/// `resolveSkillResource`: a relative path inside the skill's bundle, with
/// no hidden part and no way out (a link included).
pub(crate) fn resolve_in_bundle(root: &Path, resource: &str) -> Result<PathBuf, String> {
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
    path.starts_with(&root)
        .then_some(path)
        .ok_or_else(|| "Path is outside the skill bundle.".into())
}

/// The ids of skills shipped as a directory bundle (a `SKILL.md` source).
pub(crate) fn bundled(snap: &skill_registry::Snapshot) -> impl Iterator<Item = &str> {
    snap.skills
        .iter()
        .filter(|s| s.sources.first().is_some_and(|s| is_skill_md(&s.path)))
        .map(|s| s.id.as_str())
}

fn is_skill_md(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("skill.md"))
}

/// `skillResourceRoot`: the directory of a registered, user-visible skill
/// that has a `SKILL.md`, never a caller-supplied root.
pub(crate) async fn bundle_root(
    state: &AppState,
    user: &str,
    ws: Option<&str>,
    skill_id: &str,
) -> Result<PathBuf, String> {
    let snap = skills::snapshot(state).await.map_err(|e| e.to_string())?;
    let Some(skill) = skills::registry_get(state, &snap, skill_id, Some(user), ws)
        .await
        .map_err(|e| e.to_string())?
    else {
        // A guessed id gets the valid ones, so a small model has a next step.
        let hidden = skills::hidden_ids(state, Some(user))
            .await
            .unwrap_or_default();
        let ids: Vec<&str> = bundled(&snap)
            .filter(|id| !hidden.contains(*id))
            .take(12)
            .collect();
        return Err(if ids.is_empty() {
            format!(
                "Unknown skill '{skill_id}'. No skill here has supporting files, so read_skill_resource cannot help; read files of the task with the file tools instead."
            )
        } else {
            format!(
                "Unknown skill '{skill_id}'. Skills with supporting files: {}. For files of the task, use the file tools instead.",
                ids.join(", ")
            )
        });
    };
    let source = snap
        .get(skill["id"].as_str().unwrap_or_default())
        .and_then(|s| s.sources.first())
        .map(|s| PathBuf::from(&s.path))
        .filter(|p| p.to_str().is_some_and(is_skill_md))
        .ok_or("This skill has no directory bundle of supporting files.")?;
    source
        .parent()
        .ok_or("This skill has no directory bundle of supporting files.")?
        .canonicalize()
        .map_err(|e| e.to_string())
}

/// `readSkillResource`: a directory lists, a text file reads.
fn read_resource(root: &Path, resource: &str) -> Result<Value, String> {
    let path = resolve_in_bundle(root, resource)?;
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

pub(crate) fn text(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// `listAvailableTemplates`: the pipeline templates `c` may run.
pub(crate) async fn templates(c: &Caller) -> Result<Vec<Value>, String> {
    let state = c.state.upgrade().ok_or("front shut down")?;
    let body = reply(
        crate::routes::pipelines::templates(State(state), axum::Extension(principal(c).await))
            .await,
    )?;
    Ok(body["templates"].as_array().cloned().unwrap_or_default())
}

/// The tool named `name`, for `c`.
#[allow(clippy::too_many_lines)] // one arm per tool
pub(crate) async fn call(c: &Caller, name: &str, args: Value) -> Result<String, String> {
    let state = c.state.upgrade().ok_or("front shut down")?;
    let p = principal(c).await;
    let ws = c.workspace_id.as_deref();
    match name {
        "list_skills" => {
            let snap = skills::snapshot(&state).await.map_err(|e| e.to_string())?;
            let all = skills::all_skills(&state, &snap, Some(&c.user_id), ws)
                .await
                .map_err(|e| e.to_string())?;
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
            let id = args["skill_id"]
                .as_str()
                .ok_or("get_skill: 'skill_id' must be a string.")?;
            let snap = skills::snapshot(&state).await.map_err(|e| e.to_string())?;
            let skill = skills::registry_get(&state, &snap, id, Some(&c.user_id), ws)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!("Unknown skill '{id}'. Call list_skills to see available ids.")
                })?;
            let sid = skill["id"].as_str().unwrap_or_default().to_owned();
            if !is_external(&sid) {
                if let Some(native) = state.native.as_ref() {
                    native.skills().record_usage(
                        state.db().map_err(|e| e.to_string())?,
                        std::slice::from_ref(&sid),
                    );
                }
                record_skill_load(c, &state, &sid).await;
            }
            Ok(full_text(&skill))
        }
        "update_skill" => {
            let id = text(&args, "skill_id").ok_or("skill_id must be a non-empty string")?;
            if args.get("workspaceId").is_some() {
                return Err(
                    "Where a skill applies is the user's choice, on the Skills page.".into(),
                );
            }
            let mut fields = args.clone();
            fields.as_object_mut().map(|o| o.remove("skill_id"));
            let db = state.db().map_err(|e| e.to_string())?.clone();
            let before = crate::self_changes::skill_row(&db, &id).await;
            let skill = id.clone();
            let r = skills::update_skill(
                State(state.clone()),
                axum::Extension(p),
                crate::routes::DecodedParam(id),
                axum::extract::RawQuery(None),
                Bytes::from(fields.to_string()),
            )
            .await;
            let out = reply(r).map(|v| v.to_string());
            if out.is_ok() {
                crate::self_changes::record_skill(&db, &c.user_id, &c.session_id, &skill, before)
                    .await;
            }
            out
        }
        "read_skill_resource" => {
            let (Some(id), Some(path)) = (text(&args, "skill_id"), text(&args, "path")) else {
                return Err("skill_id and path must be strings.".into());
            };
            let root = bundle_root(&state, &c.user_id, ws, &id).await?;
            tokio::task::spawn_blocking(move || read_resource(&root, &path))
                .await
                .map_err(|e| e.to_string())?
                .map(|v| v.to_string())
        }
        "run_skill_script" => crate::skill_script::run(c, &state, &args).await,
        _ => Err(format!(
            "Tool \"{name}\" is not available on this backend yet."
        )),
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
