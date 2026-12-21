//! The `repo_registry` tool group (src/tools/repo-registry/index.ts): the
//! agent's map of a multi-repo suite. The registry reads and scan are the
//! `/api/workspace/repos` handlers run as the agent's user in the turn's
//! workspace (so a space turn gets the route's answer for a space); the
//! symbol index is read from `workspace_repos.symbol_index` as `scanUserRepos`
//! stored it.

use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use octipus_models::js;
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};

use super::route::{Front, block, failed, schema, str_arg, string_of, value};
use crate::pipeline::Principal;
use crate::routes::{DecodedPath, workspace};

const ID: &str = "repo_registry";
const KINDS: [&str; 10] = [
    "function",
    "method",
    "class",
    "interface",
    "type",
    "enum",
    "struct",
    "trait",
    "module",
    "constant",
];
const REPO_ARG: &str = "Unique repo name, id, or absolute path";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "Read the repo registry and dependency graph",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "scan",
        description: "Scan the workspace to refresh the repo registry",
        default_level: Level::Allow,
        dangerous: false,
    },
];

pub(crate) struct RepoRegistry {
    front: Front,
    handlers: Vec<Handler>,
}

impl RepoRegistry {
    pub(crate) fn new(front: Front) -> Self {
        Self {
            front,
            handlers: handlers(),
        }
    }
}

fn handlers() -> Vec<Handler> {
    let repo = || json!({ "repo": { "type": "string", "description": REPO_ARG } });
    let h = |name, description, parameters, permission_action| Handler {
        name,
        description,
        parameters,
        permission_action,
    };
    vec![
        h(
            "list_repos",
            "List the repositories in this workspace — the map of the suite. Use this FIRST in a multi-repo workspace to learn what exists before reading any files. Each entry shows kind (product/library/app/infra), languages, whether it has a curated AGENTS.md, and how many in-suite dependents/dependencies it has. Returns [] if nothing has been scanned yet — call scan_repos then.",
            schema(&json!({}), &[]),
            "read",
        ),
        h(
            "get_repo",
            "Read one repository: its structural digest (top-level dirs, entry points, build/test/lint commands), a symbol outline (the files with the most declarations and what they define), languages, and its in-suite dependency neighbours. This is the cheap \"mental model\" — read it before the files, then find_symbol to open the right one.",
            schema(&repo(), &["repo"]),
            "read",
        ),
        h(
            "find_symbol",
            "Find where a symbol is defined in a repository — functions, classes, interfaces, types, enums, structs, traits and methods (as Owner.method) — with file path and line, from the index built at scan time. Exact and prefix matches rank first. Use this instead of grepping the tree; then read only the file it names.",
            schema(
                &json!({
                    "repo": { "type": "string", "description": REPO_ARG },
                    "query": { "type": "string", "description": "Symbol name, or part of one (case-insensitive)" },
                    "kind": { "type": "string", "description": "Restrict to one kind", "enum": KINDS },
                    "limit": { "type": "number", "description": "Max results (default 50, max 200)" },
                }),
                &["repo", "query"],
            ),
            "read",
        ),
        h(
            "repo_dependents",
            "List the repositories that depend on the given repo — i.e. what may break if you change it. Use before editing a shared library.",
            schema(&repo(), &["repo"]),
            "read",
        ),
        h(
            "repo_dependencies",
            "List the in-suite repositories the given repo depends on (only repos present in the registry, not external packages).",
            schema(&repo(), &["repo"]),
            "read",
        ),
        h(
            "scan_repos",
            "Scan the workspace to (re)build the repo registry — detects repositories, their manifests, languages, AGENTS.md, and dependency edges. Run this once at the start of multi-repo work, or after repos are added.",
            schema(&json!({}), &[]),
            "scan",
        ),
    ]
}

/// `resolveRepo`: by id or path, else by name (case-insensitive).
fn resolve<'a>(repos: &'a [Value], reference: &str) -> Result<Option<&'a Value>, ToolError> {
    let v = js::trim(reference);
    let field = |r: &Value, k: &str| r[k].as_str().map(str::to_owned);
    if let Some(r) = repos
        .iter()
        .find(|r| field(r, "id").as_deref() == Some(v) || field(r, "path").as_deref() == Some(v))
    {
        return Ok(Some(r));
    }
    let lower = v.to_lowercase();
    let matches: Vec<&Value> = repos
        .iter()
        .filter(|r| field(r, "name").is_some_and(|n| n.to_lowercase() == lower))
        .collect();
    if matches.len() > 1 {
        return Err(failed(format!(
            "Repository name \"{v}\" is ambiguous. Use a repository id or absolute path from list_repos."
        )));
    }
    Ok(matches.first().copied())
}

/// `outlineSymbols`: one line per file, the busiest first.
fn outline(index: &Value) -> String {
    let files = index["files"].as_array().map_or(&[][..], Vec::as_slice);
    if files.is_empty() {
        return String::new();
    }
    let (max_files, max_per_file) = (60, 12);
    let mut ranked: Vec<(String, Vec<String>, usize)> = files
        .iter()
        .map(|f| {
            let syms = f["symbols"].as_array().map_or(&[][..], Vec::as_slice);
            let visible: Vec<&Value> = syms
                .iter()
                .filter(|s| s["exported"] != json!(false))
                .collect();
            let shown = if visible.is_empty() {
                syms.iter().collect()
            } else {
                visible
            };
            (
                f["path"].as_str().unwrap_or_default().to_owned(),
                shown
                    .iter()
                    .map(|s| s["name"].as_str().unwrap_or_default().to_owned())
                    .collect(),
                syms.len(),
            )
        })
        .collect();
    ranked.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let mut lines: Vec<String> = ranked
        .iter()
        .take(max_files)
        .map(|(path, names, _)| {
            let more = names.len().saturating_sub(max_per_file);
            let tail = if more > 0 {
                format!(" (+{more})")
            } else {
                String::new()
            };
            format!(
                "{path}: {}{tail}",
                names
                    .iter()
                    .take(max_per_file)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect();
    if ranked.len() > max_files {
        lines.push(format!(
            "… {} more files (find_symbol searches all of them)",
            ranked.len() - max_files
        ));
    }
    lines.join("\n")
}

/// `findSymbols`: substring match on the name, exact and prefix matches first.
fn find_symbols(index: &Value, query: &str, kind: Option<&str>, limit: Option<f64>) -> Vec<Value> {
    let q = js::trim(query).to_lowercase();
    if q.is_empty() {
        return vec![];
    }
    let limit = limit.filter(|n| n.is_finite()).map_or(50, |n| {
        #[allow(clippy::cast_possible_truncation)]
        let n = n.floor() as i64;
        usize::try_from(n.clamp(1, 200)).unwrap_or(50)
    });
    let mut hits: Vec<(u8, String, String, Value)> = Vec::new();
    for file in index["files"].as_array().into_iter().flatten() {
        let path = file["path"].as_str().unwrap_or_default();
        for s in file["symbols"].as_array().into_iter().flatten() {
            if kind.is_some_and(|k| s["kind"].as_str() != Some(k)) {
                continue;
            }
            let name = s["name"].as_str().unwrap_or_default().to_lowercase();
            let short = name.rsplit_once('.').map_or(name.as_str(), |(_, t)| t);
            let rank = if short == q || name == q {
                0
            } else if short.starts_with(&q) || name.starts_with(&q) {
                1
            } else if name.contains(&q) {
                2
            } else {
                continue;
            };
            let mut hit = s.clone();
            hit["path"] = path.into();
            hits.push((
                rank,
                s["name"].as_str().unwrap_or_default().to_owned(),
                path.to_owned(),
                hit,
            ));
        }
    }
    hits.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    hits.into_iter().take(limit).map(|h| h.3).collect()
}

impl RepoRegistry {
    async fn list(&self, p: &Principal) -> Result<Value, ToolError> {
        value(workspace::repos(State(Arc::clone(&self.front.state)), Extension(p.clone())).await)
    }

    async fn symbol_index(&self, user: &str, id: &str) -> Result<Option<Value>, ToolError> {
        let db = self.front.state.db().map_err(|e| failed(e.to_string()))?;
        let text: Option<String> = sqlx::query_scalar(
            "SELECT symbol_index::text FROM workspace_repos WHERE user_id = $1::uuid AND id = $2::uuid",
        )
        .bind(user)
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(|e| failed(e.to_string()))?
        .flatten();
        Ok(text
            .and_then(|t| serde_json::from_str(&t).ok())
            .filter(|v: &Value| !v.is_null()))
    }

    #[allow(clippy::too_many_lines)] // one arm per handler
    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let p = self.front.principal(ctx).await?;
        let st = || State(Arc::clone(&self.front.state));
        let listed = self.list(&p).await?;
        if listed.get("error").is_some() {
            return Ok(listed);
        }
        let repos: Vec<Value> = listed["repos"].as_array().cloned().unwrap_or_default();
        let ambiguous = listed["ambiguousPackages"].clone();
        let reference = args.get("repo").map_or_else(String::new, string_of);
        let missing =
            || json!({ "error": format!("No repo matching \"{reference}\". Call list_repos.") });
        if name == "list_repos" {
            let summaries: Vec<Value> = repos
                .iter()
                .map(|r| {
                    let mut r = r.clone();
                    if let Some(m) = r.as_object_mut() {
                        m.remove("lastScannedAt");
                    }
                    r
                })
                .collect();
            return Ok(json!({
                "count": summaries.len(),
                "ambiguousPackages": ambiguous,
                "dependencyScope": "Declared direct package dependencies; ambiguous providers are omitted.",
                "repos": summaries,
            }));
        }
        if name == "scan_repos" {
            let scanned = value(workspace::scan(st(), Extension(p.clone())).await)?;
            if scanned.get("error").is_some() {
                return Ok(scanned);
            }
            // The conversation's root prompt replays the suite as first seen; a
            // rescan is the explicit refresh.
            if crate::pipeline::workspace::is_uuid(&ctx.session_id) {
                let db = self.front.state.db().map_err(|e| failed(e.to_string()))?;
                if let Err(e) = sqlx::query("UPDATE sessions SET context = coalesce(context, '{}'::jsonb) - 'staticPrompt' WHERE id = $1::uuid")
                    .bind(&ctx.session_id)
                    .execute(db)
                    .await
                {
                    tracing::debug!(%e, "staticPrompt not cleared; the next clear refreshes it");
                }
            }
            let after = self.list(&p).await?;
            let by_id: Vec<Value> = after["repos"].as_array().cloned().unwrap_or_default();
            let out: Vec<Value> = scanned["repos"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| {
                    let languages = by_id
                        .iter()
                        .find(|b| b["id"] == r["id"])
                        .map_or(json!([]), |b| b["languages"].clone());
                    json!({ "name": r["name"], "kind": r["kind"], "languages": languages })
                })
                .collect();
            return Ok(json!({
                "scanned": scanned["scanned"],
                "edges": after["edges"].as_array().map_or(0, Vec::len),
                "repos": out,
            }));
        }
        let Some(repo) = resolve(&repos, &reference)? else {
            return Ok(missing());
        };
        let id = repo["id"].as_str().unwrap_or_default().to_owned();
        if name == "find_symbol" {
            let Some(index) = self.symbol_index(&ctx.user_id, &id).await? else {
                return Ok(
                    json!({ "repo": repo["name"], "count": 0, "symbols": [], "note": "No symbol index yet — call scan_repos." }),
                );
            };
            let kind = str_arg(args, "kind").filter(|k| KINDS.contains(k));
            let hits = find_symbols(
                &index,
                &args.get("query").map_or_else(String::new, string_of),
                kind,
                args.get("limit").and_then(Value::as_f64),
            );
            return Ok(json!({
                "repo": repo["name"], "count": hits.len(), "symbols": hits, "indexedAt": index["indexedAt"],
                "truncated": index["truncated"], "skippedLanguages": index["skippedLanguages"],
                "skippedFiles": index["skippedFiles"], "unsupportedExtensions": index["unsupportedExtensions"],
                "warnings": index["warnings"],
                "note": "Scan-time snapshot. Read current files before editing; run scan_repos after code changes to refresh symbols.",
            }));
        }
        let detail = value(
            workspace::repo(st(), Extension(p.clone()), DecodedPath(vec![id.clone()])).await,
        )?;
        if detail.get("error").is_some() {
            return Ok(detail);
        }
        let brief = |k: &str| {
            detail[k]
                .as_array()
                .into_iter()
                .flatten()
                .map(|n| json!({ "name": n["name"], "id": n["id"] }))
                .collect::<Vec<_>>()
        };
        let names = |k: &str| {
            detail[k]
                .as_array()
                .into_iter()
                .flatten()
                .map(|n| n["name"].clone())
                .collect::<Vec<_>>()
        };
        match name {
            "repo_dependents" => {
                let d = brief("dependents");
                Ok(
                    json!({ "repo": detail["name"], "ambiguousPackages": ambiguous, "count": d.len(), "dependents": d }),
                )
            }
            "repo_dependencies" => {
                let d = brief("dependencies");
                Ok(
                    json!({ "repo": detail["name"], "ambiguousPackages": ambiguous, "count": d.len(), "dependencies": d }),
                )
            }
            "get_repo" => {
                let mut m = Map::new();
                m.insert("id".into(), detail["id"].clone());
                m.insert("ambiguousPackages".into(), ambiguous);
                for k in ["name", "kind", "path", "languages"] {
                    m.insert(k.into(), detail[k].clone());
                }
                for k in ["packageName", "remoteUrl", "defaultBranch"] {
                    if !detail[k].is_null() {
                        m.insert(k.into(), detail[k].clone());
                    }
                }
                m.insert("hasAgentsMd".into(), detail["hasAgentsMd"].clone());
                if !detail["repoMap"].is_null() {
                    m.insert("repoMap".into(), detail["repoMap"].clone());
                }
                if let Some(ix) = self.symbol_index(&ctx.user_id, &id).await? {
                    m.insert("symbols".into(), json!({
                        "files": ix["fileCount"], "symbols": ix["symbolCount"], "indexedAt": ix["indexedAt"],
                        "truncated": ix["truncated"], "skippedLanguages": ix["skippedLanguages"],
                        "skippedFiles": ix["skippedFiles"], "unsupportedExtensions": ix["unsupportedExtensions"],
                        "warnings": ix["warnings"], "outline": outline(&ix),
                    }));
                }
                m.insert("dependencies".into(), names("dependencies").into());
                m.insert("dependents".into(), names("dependents").into());
                if !detail["lastScannedAt"].is_null() {
                    m.insert("lastScannedAt".into(), detail["lastScannedAt"].clone());
                }
                Ok(Value::Object(m))
            }
            _ => Ok(json!({ "error": format!("Tool 'repo_registry__{name}' not found") })),
        }
    }
}

impl ToolGroup for RepoRegistry {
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
        block(self.run_async(name, args, ctx))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_rank_exact_then_prefix_then_substring() {
        let index = json!({ "files": [
            { "path": "b.rs", "symbols": [{ "name": "Foo.parse", "kind": "method", "line": 3 }, { "name": "parser", "kind": "function", "line": 1 }] },
            { "path": "a.rs", "symbols": [{ "name": "reparse", "kind": "function", "line": 9 }] },
        ] });
        let hits = find_symbols(&index, "Parse", None, None);
        let names: Vec<_> = hits
            .iter()
            .map(|h| h["name"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(names, ["Foo.parse", "parser", "reparse"]);
        assert_eq!(find_symbols(&index, "parse", Some("method"), None).len(), 1);
        assert!(outline(&index).starts_with("b.rs: Foo.parse, parser"));
    }
}
