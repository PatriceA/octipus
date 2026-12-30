//! `GET /api/search?q&limit` (src/api/routes/search.ts): the command
//! palette's search over the caller's sessions and hooks of the request's workspace, the models and
//! skills they may see, their knowledge (keyword search), and, for an admin,
//! the enabled tools. Each section fails on its own (`Promise.allSettled`):
//! a failed one contributes nothing.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use octipus_models::js;
use octipus_models::registry::ModelRegistry;
use octipus_rag::{GuestKnowledge, KnowledgeScope, SearchScope, workspace_rule};
use octipus_tools::{WorkspaceConfig, WorkspaceFs};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::notifications::query_map;
use super::spaces::{Sp, membership_of};
use super::tool_registry::{all as all_tools, enabled_modules, is_tool_on};
use super::workspace::config_paths;
use crate::AppState;
use crate::pipeline::{Failure, Native, Principal, Reply, User, Workspace};

/// `arr.slice(0, n)` with JavaScript's negative and `NaN` ends.
fn js_take<T>(mut v: Vec<T>, n: f64) -> Vec<T> {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let end = if n.is_nan() {
        0
    } else if n < 0.0 {
        (v.len() as f64 + n.ceil()).max(0.0) as usize
    } else {
        n.min(v.len() as f64) as usize
    };
    v.truncate(end);
    v
}

/// `s.toLowerCase().includes(lower)`.
fn has(s: &str, lower: &str) -> bool {
    s.to_lowercase().contains(lower)
}

fn st<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}

/// `a || b`: `a` unless it is empty or null.
fn or<'a>(a: Option<&'a str>, b: &'a str) -> &'a str {
    a.filter(|s| !s.is_empty()).unwrap_or(b)
}

/// The LIMIT Postgres takes, or `None` where Node's query fails (`NaN`, negative).
#[allow(clippy::cast_possible_truncation)]
fn sql_limit(limit: f64) -> Option<i64> {
    (limit.is_finite() && limit >= 0.0).then(|| limit.min(9.0e18) as i64)
}

/// The rows of `sql` over `$1` the user, `$2` the pattern, `$3` the limit and
/// `more` from `$4`.
async fn json_rows(
    db: &PgPool,
    sql: &str,
    uid: &str,
    pattern: &str,
    limit: Option<i64>,
    more: &[Option<&str>],
) -> Vec<Value> {
    let Some(limit) = limit else {
        return vec![];
    };
    let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(uid)
        .bind(pattern)
        .bind(limit);
    for value in more {
        q = q.bind(value);
    }
    q.fetch_all(db)
        .await
        .ok()
        .and_then(|t| super::notes::rows(&t).ok())
        .unwrap_or_default()
}

/// `ftsSearch(principalKnowledgeScope(principal), term, limit, …)` with the
/// repo boundary; `[]` on any failure (the route's `catch`).
async fn knowledge(
    state: &AppState,
    native: &Native,
    p: &Principal,
    user: &User,
    term: &str,
    limit: Option<i64>,
) -> Vec<Value> {
    let Some(limit) = limit else {
        return vec![];
    };
    let run = async {
        let paths = config_paths(native).await.ok()?;
        let (scope, repos) = match &p.workspace {
            Some(Workspace::Shared { id, role, .. }) => {
                let guest = if role == "guest" {
                    let sp = Sp::new(state).await.ok()?;
                    let folders = membership_of(&sp, &user.id, id)
                        .await
                        .ok()?
                        .and_then(|m| m.scope)
                        .map(|s| s.folders);
                    match folders {
                        Some(folders) => {
                            let config = WorkspaceConfig {
                                root_path: paths.root.clone(),
                                additional_paths: Vec::new(),
                                session_folders: true,
                            };
                            Some(GuestKnowledge {
                                folders,
                                files_root: WorkspaceFs::for_space(&config, id, None).ok()?.root,
                            })
                        }
                        None => None,
                    }
                } else {
                    None
                };
                (
                    KnowledgeScope::Space {
                        workspace_id: id.clone(),
                        guest,
                    },
                    vec![],
                )
            }
            ws => {
                let ws = match ws {
                    Some(Workspace::Personal { id }) => Some(id.clone()),
                    _ => None,
                };
                let graph =
                    crate::repo_graph::load_repo_graph(&native.db, &paths, &user.id, ws.as_deref())
                        .await
                        .ok()?;
                (
                    KnowledgeScope::Personal {
                        user_id: user.id.clone(),
                        workspace_id: ws,
                    },
                    graph.repos.into_iter().map(|r| r.id).collect(),
                )
            }
        };
        let search = SearchScope {
            allowed_repo_ids: Some(repos),
            ..SearchScope::default()
        };
        octipus_rag::fts_search(&native.db, &scope, term, limit, &[], &search)
            .await
            .ok()
    };
    run.await
        .unwrap_or_default()
        .into_iter()
        .map(|k| {
            let relevance = if k.similarity != 0.0 && !k.similarity.is_nan() {
                format!(
                    " - relevance: {}%",
                    js::number_to_string((k.similarity * 100.0 + 0.5).floor())
                )
            } else {
                String::new()
            };
            json!({
                "id": k.id, "type": "knowledge",
                "title": or(k.abstract_text.as_deref(), or(Some(&k.source_id), "Knowledge entry")),
                "subtitle": format!("{}{relevance}", k.purpose),
                "href": "/knowledge",
            })
        })
        .collect()
}

/// The enabled tools matching `lower` (admins only).
async fn tools_matching(native: &Native, user: &User, lower: &str) -> Vec<Value> {
    if !user.is_admin {
        return vec![];
    }
    let on = enabled_modules(native).await;
    all_tools()
        .iter()
        .filter(|t| is_tool_on(t.id(), &on))
        .filter(|t| {
            has(st(&t.manifest, "name"), lower)
                || has(t.id(), lower)
                || has(st(&t.manifest, "description"), lower)
        })
        .map(|t| {
            json!({
                "id": t.id(), "type": "tool", "title": t.manifest["name"],
                "subtitle": t.manifest["description"], "href": "/tools",
            })
        })
        .collect::<Vec<_>>()
}

/// `GET /api/search`.
pub(crate) async fn search(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let Some(term) = q.get("q") else {
        return Err(Failure::Validation("query".into()));
    };
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let term = js::trim(term);
    if js::utf16_len(term) < 2 {
        return Ok(Reply::ok(json!({ "results": [] })));
    }
    let limit = q
        .get("limit")
        .filter(|l| !l.is_empty())
        .map_or(10.0, |l| js::parse_int(l).unwrap_or(f64::NAN));
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let db = &native.db;
    let pattern = format!("%{term}%");
    let lower = term.to_lowercase();
    let lim = sql_limit(limit);

    let ws = [p.workspace_id()];
    let sessions_sql = format!(
        "SELECT json_build_object('id', id, 'title', title, 'channelType', channel_type, 'status', status)::text
         FROM sessions s WHERE s.user_id::text = $1 AND s.kind <> 'automation' AND {}
           AND s.title ILIKE $2 LIMIT $3",
        workspace_rule("s.workspace_id", "$4")
    );
    let sessions = json_rows(db, &sessions_sql, &user.id, &pattern, lim, &ws);
    let hooks_sql = format!(
        "SELECT json_build_object('id', id, 'name', name, 'description', description, 'trigger', trigger)::text
         FROM hooks h WHERE h.user_id::text = $1 AND {}
           AND (name ILIKE $2 OR description ILIKE $2) LIMIT $3",
        workspace_rule("h.workspace_id", "$4")
    );
    let hooks = json_rows(db, &hooks_sql, &user.id, &pattern, lim, &ws);
    let skills_sql = format!(
        "SELECT json_build_object('id', id, 'name', name, 'description', description, 'category', category)::text
         FROM skills WHERE (is_system = true OR user_id::text = $1
             OR org_id IN (SELECT org_id FROM org_members WHERE user_id::text = $1))
           AND {}
           AND (name ILIKE $2 OR description ILIKE $2) LIMIT $3",
        workspace_rule("workspace_id", "$4")
    );
    let skills = json_rows(db, &skills_sql, &user.id, &pattern, lim, &ws);
    let models = async {
        let rows = ModelRegistry::new(db.clone())
            .get_models_for_user(&user.id)
            .await
            .unwrap_or_default();
        js_take(
            rows.into_iter().filter(|m| has(&m.name, &lower)).collect(),
            limit,
        )
    };
    let tools = tools_matching(native, user, &lower);
    let (sessions, hooks, models, skills, knowledge, tools) = tokio::join!(
        sessions,
        hooks,
        models,
        skills,
        knowledge(&state, native, &p, user, term, lim),
        tools
    );

    let mut results = shape(&sessions, &hooks, &models, &skills);
    results.extend(knowledge);
    results.extend(tools);
    Ok(Reply::ok(
        json!({ "results": js_take(results, limit * 3.0) }),
    ))
}

/// The session, hook, model and skill rows as results, in that order.
fn shape(
    sessions: &[Value],
    hooks: &[Value],
    models: &[octipus_models::registry::ModelConfigRow],
    skills: &[Value],
) -> Vec<Value> {
    let mut results: Vec<Value> = vec![];
    results.extend(sessions.iter().map(|s| {
        json!({
            "id": s["id"], "type": "session",
            "title": or(s["title"].as_str(), "Untitled session"),
            "subtitle": format!("{} - {}", st(s, "channelType"), st(s, "status")),
            "href": format!("/chat?session={}", st(s, "id")),
        })
    }));
    results.extend(hooks.iter().map(|h| {
        let fallback = format!("Trigger: {}", st(h, "trigger"));
        json!({
            "id": h["id"], "type": "hook", "title": h["name"],
            "subtitle": or(h["description"].as_str(), &fallback),
            "href": format!("/hooks?hook={}", st(h, "id")),
        })
    }));
    results.extend(models.iter().map(|m| {
        json!({
            "id": m.id, "type": "model", "title": m.name,
            "subtitle": format!("{} - {}", m.provider, m.model_id), "href": "/models",
        })
    }));
    results.extend(skills.iter().map(|s| {
        let desc = s["description"]
            .as_str()
            .map(|d| &d[..js::utf16_to_byte(d, 80)]);
        let subtitle = match desc.filter(|d| !d.is_empty()) {
            Some(d) => json!(d),
            None => s["category"].clone(),
        };
        json!({ "id": s["id"], "type": "skill", "title": s["name"], "subtitle": subtitle, "href": "/skills" })
    }));
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_and_limits_like_javascript() {
        let v = || vec![1, 2, 3, 4];
        assert_eq!(js_take(v(), 2.0), vec![1, 2]);
        assert_eq!(js_take(v(), 10.0), v());
        assert_eq!(js_take(v(), -1.0), vec![1, 2, 3]);
        assert_eq!(js_take(v(), -9.0), Vec::<i32>::new());
        assert_eq!(js_take(v(), f64::NAN), Vec::<i32>::new());
        assert_eq!(sql_limit(10.0), Some(10));
        assert_eq!(sql_limit(-1.0), None);
        assert_eq!(sql_limit(f64::NAN), None);
        assert_eq!(or(Some(""), "x"), "x");
        assert_eq!(or(None, "x"), "x");
        assert_eq!(or(Some("a"), "x"), "a");
    }
}
