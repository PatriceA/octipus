//! Calls of a package's own tools as the signed-in user: the page bridge
//! (`POST /api/plugins/{name}/call/{tool}`), dashboard widgets, the protected
//! view (src/api/routes/plugin-protection.ts) and the setup check. Each call
//! takes `MCPBridge.callTool`'s authorization (`authorizeMcpDispatch`): the
//! tool's declared effect as default, the user's permission rules, an
//! `external` effect always asked; nobody to ask, so an ASK refuses unless the
//! user confirmed this one call in the app.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use octipus_plugins::PluginError;
use octipus_plugins::registry::server_id;
use octipus_plugins::service::PackageRow;
use octipus_tools::ToolError;
use octipus_tools::mcp_client::dispatch::Declared;
use octipus_tools::middleware::credential_refusal;
use octipus_tools::permissions::{Level, Permission, Rules, Scope, check};
use serde_json::{Map, Value, json};

use super::{
    Out, Params, audit, body_object, db, declared_tool, find_row, has_scope, invalid, is_shared,
    json_len, limited, max_len, name_ok, ok, opt_bool, opt_record, package_audit, param,
    protection, protection_approval, reply, run_problem, runtime, tool_effect, ui, user_denied,
    user_id, with_header, workspace_id,
};
use crate::AppState;
use crate::pipeline::{Failure, Principal};
use crate::plugin_runtime::PluginRuntime;
use crate::routes::plugin_host::{HostCallContext, HostCallKind, issue_host_call_meta};

const MAX_ARGS_CHARS: usize = 100_000;

/// Why a call did not run or failed.
#[derive(Debug)]
pub(super) enum CallError {
    /// `ApprovalBlockedError`.
    Approval(String),
    Other(String),
}

impl CallError {
    fn message(&self) -> &str {
        match self {
            Self::Approval(m) | Self::Other(m) => m,
        }
    }
}

/// The level of a tool nobody set a rule for, by its declared effect.
fn default_level(effect: &str) -> Level {
    if effect == "read" {
        Level::Allow
    } else {
        Level::Ask
    }
}

/// One call of `tool` of package `row` as `user`, authorized first.
/// `confirmed`: the user approved this exact call in the app.
#[allow(clippy::too_many_arguments)] // the bridge's call context, field by field
#[allow(clippy::too_many_lines)] // authorizeMcpDispatch and callTool, step by step
pub(super) async fn call_tool(
    state: &Arc<AppState>,
    rt: &PluginRuntime,
    row: &PackageRow,
    tool: &str,
    args: &Map<String, Value>,
    user: &str,
    workspace: Option<&str>,
    kind: HostCallKind,
    confirmed: Option<&str>,
    session: Option<&str>,
) -> Result<Value, CallError> {
    let server = server_id(&row.name);
    let action = format!("{server}.{tool}");
    let other = |e: Failure| CallError::Other(format!("{e:?}"));
    let Some(effect) = tool_effect(&row.manifest, tool) else {
        return Err(CallError::Other(format!(
            "Permission denied for mcp.{action}: the plugin package does not declare this tool"
        )));
    };
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| CallError::Other("no database".into()))?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or_else(|| CallError::Other("settings unavailable".into()))?;
    let rules = Rules::from_setting(Some(&settings.permission_rules));
    let scope = Scope {
        user_id: user.to_owned(),
        session_id: String::new(),
        workspace_id: workspace.map(str::to_owned),
        ..Scope::default()
    };
    let manifest = Permission {
        action: "call",
        description: "",
        default_level: default_level(effect),
        dangerous: false,
    };
    let checked = check(
        &native.db,
        &rules,
        &scope,
        "mcp",
        &action,
        args,
        Some(&manifest),
        confirmed.is_some(),
    )
    .await
    .map_err(CallError::Other)?;
    // An external effect is always asked: a rule may deny it, never wave it through.
    let level = if effect == "external" && checked.level == Level::Allow {
        Level::Ask
    } else {
        checked.level
    };
    let mut source = "policy".to_owned();
    match level {
        Level::Deny => {
            return Err(CallError::Other(format!(
                "Permission denied for mcp.{action}"
            )));
        }
        Level::Ask => match confirmed {
            Some(prior) => prior.clone_into(&mut source),
            None => {
                return Err(CallError::Approval(format!(
                    "mcp.{action}: {}",
                    checked.reason.as_deref().unwrap_or("approval required")
                )));
            }
        },
        Level::Allow => {}
    }
    let agent = format!("plugin-{}", uuid::Uuid::new_v4());
    audit(
        &native.db,
        user,
        "permission_granted",
        "tool",
        &format!("mcp.{action}"),
        json!({ "authorizationSource": source, "agentId": agent, "action": action, "toolId": "mcp" }),
    )
    .await
    .map_err(other)?;
    run_tool(
        state, rt, &row.name, tool, args, user, workspace, kind, session,
    )
    .await
    .map_err(|e| CallError::Other(e.message().to_owned()))
}

/// The authorized call itself, with the host token of `kind`.
#[allow(clippy::too_many_arguments)] // the bridge's call context, field by field
async fn run_tool(
    state: &Arc<AppState>,
    rt: &PluginRuntime,
    package: &str,
    tool: &str,
    args: &Map<String, Value>,
    user: &str,
    workspace: Option<&str>,
    kind: HostCallKind,
    session: Option<&str>,
) -> Result<Value, ToolError> {
    let server = server_id(package);
    let ctx = HostCallContext {
        user_id: user,
        workspace_id: workspace,
        session_id: session,
        kind,
    };
    // A token that cannot be issued sends the call without it, never fails it.
    let grant = issue_host_call_meta(state, rt, package, tool, &ctx)
        .await
        .unwrap_or_else(|err| {
            tracing::error!(
                ?err,
                server,
                tool,
                "Plugin host API token could not be issued; calling without it"
            );
            None
        });
    let (meta, _release) = grant.map_or((None, None), |(m, r)| (Some(m), Some(r)));
    rt.servers
        .call(&rt.svc, &server, tool, &Value::Object(args.clone()), meta)
        .await
        .map_err(|e| match e {
            // The checks before the tool runs.
            PluginError::Load(m) => ToolError::NotExecuted(m),
            other => ToolError::Failed(other.to_string()),
        })
}

/// A tool call of an agent's turn in `session`: `authorize` judges it as any
/// other tool call of that turn, by the action and what the package's manifest
/// declares. `Err`: why it did not run or failed.
#[allow(clippy::too_many_arguments)] // the acting context, field by field
pub(crate) async fn call_in_turn<F>(
    state: &Arc<AppState>,
    pkg: &str,
    tool: &str,
    args: &Map<String, Value>,
    user: &str,
    workspace: Option<&str>,
    session: &str,
    kind: HostCallKind,
    authorize: impl FnOnce(String, Declared) -> F + Send,
) -> Result<Value, ToolError>
where
    F: Future<Output = Result<(), ToolError>> + Send,
{
    if let Some(refusal) = credential_refusal("mcp", tool, args) {
        return Err(ToolError::NotExecuted(refusal));
    }
    let unread = |f: Failure| ToolError::NotExecuted(f.to_string());
    let rt = runtime(state).await.map_err(unread)?;
    let row = find_row(&rt, pkg)
        .await
        .map_err(unread)?
        .ok_or_else(|| ToolError::NotExecuted(format!("Plugin package {pkg} is not installed")))?;
    let action = format!("{}.{tool}", server_id(&row.name));
    let effect = tool_effect(&row.manifest, tool).ok_or_else(|| {
        ToolError::NotExecuted(format!(
            "Permission denied for mcp.{action}: the plugin package does not declare this tool"
        ))
    })?;
    let declared = Declared {
        default_level: default_level(effect),
        read: effect == "read",
        external: effect == "external",
    };
    authorize(action, declared).await?;
    run_tool(
        state,
        &rt,
        &row.name,
        tool,
        args,
        user,
        workspace,
        kind,
        Some(session),
    )
    .await
}

/// `callPluginTool` of a call a user started outside the app's page: a
/// slash command (`kind` Command). Authorized as `user`; an ASK refuses, as
/// nobody can confirm it here. `Err`: why it did not run or failed.
#[allow(clippy::too_many_arguments)] // the acting context, field by field
pub(crate) async fn call_as(
    state: &Arc<AppState>,
    pkg: &str,
    tool: &str,
    args: &Map<String, Value>,
    user: &str,
    workspace: Option<&str>,
    session: Option<&str>,
    kind: HostCallKind,
) -> Result<Value, String> {
    let rt = runtime(state).await.map_err(|f| f.to_string())?;
    let row = find_row(&rt, pkg)
        .await
        .map_err(|f| f.to_string())?
        .ok_or_else(|| format!("Plugin package {pkg} is not installed"))?;
    call_tool(
        state, &rt, &row, tool, args, user, workspace, kind, None, session,
    )
    .await
    .map_err(|e| e.message().to_owned())
}

/// `callPluginTool` of a schedule (`actingContext({kind: 'schedule',
/// attended: false})`): authorized as `actor` with nobody to ask, no host
/// token. `Err`: why it did not run or failed.
pub(crate) async fn call_unattended(
    state: &Arc<AppState>,
    pkg: &str,
    tool: &str,
    input: &Value,
    actor: &str,
) -> Result<Value, String> {
    let rt = runtime(state).await.map_err(|f| f.to_string())?;
    let row = find_row(&rt, pkg)
        .await
        .map_err(|f| f.to_string())?
        .ok_or_else(|| format!("Plugin package {pkg} is not installed"))?;
    let args = input.as_object().cloned().unwrap_or_default();
    call_tool(
        state,
        &rt,
        &row,
        tool,
        &args,
        actor,
        None,
        HostCallKind::Unattended,
        None,
        None,
    )
    .await
    .map_err(|e| e.message().to_owned())
}

fn denied_message(m: &str) -> bool {
    let l = m.to_ascii_lowercase();
    l.contains("permission denied") || l.contains("not granted") || l.contains("revoked")
}

/// The call body `{ args?: Record, confirm?: boolean }`.
fn call_body(bytes: &[u8]) -> Result<(Map<String, Value>, bool), Failure> {
    let b = body_object(bytes)?;
    let args = opt_record(&b, "args")?.unwrap_or_default();
    Ok((args, opt_bool(&b, "confirm")? == Some(true)))
}

fn auth_required() -> axum::response::Response {
    reply(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Authentication required" }),
    )
}

async fn cross_site(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<axum::response::Response>, Failure> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let settings = native
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    Ok(
        crate::routes::plugins::cross_site_denied(headers, &settings.cors_origins)
            .map(axum::response::IntoResponse::into_response),
    )
}

fn too_many(msg: &str, retry: i64) -> axum::response::Response {
    with_header(
        reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": msg, "code": "rate_limited" }),
        ),
        "retry-after",
        &retry.max(1).to_string(),
    )
}

/// `POST /api/plugins/{name}/call/{tool}`: the page bridge.
#[allow(clippy::too_many_lines)] // Node's handler, step by step
pub(crate) async fn page_call(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Out {
    let (name, tool) = (param(&p, "name"), param(&p, "tool"));
    if !max_len(name, 50) || !max_len(tool, 64) {
        return Err(invalid("params"));
    }
    let (args, confirm) = call_body(&bytes)?;
    if !principal.is_authenticated() {
        return Ok(auth_required());
    }
    if let Some(r) = cross_site(&state, &headers).await? {
        return Ok(r);
    }
    let user = user_id(&principal).to_owned();
    if let Err(retry) = limited(&format!("plugin-call:{user}:{name}"), 20.0, 2.0) {
        return Ok(too_many(
            "Too many calls from this page; wait a moment",
            retry,
        ));
    }
    let rt = runtime(&state).await?;
    let db = db(&state)?;
    let Some(row) = find_row(&rt, name)
        .await?
        .filter(|r| r.enabled && r.manifest.get("ui").is_some_and(|u| !u.is_null()))
    else {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "No such plugin page", "code": "not_found" }),
        ));
    };
    if protection_approval(&db, &row.name).await?.is_some() {
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({ "error": "This package uses protected tools. Open its Octipus protected view.", "code": "protected_view_required" }),
        ));
    }
    let Some(decl) = declared_tool(&row.manifest, tool).filter(|d| !d.is_null()) else {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("{name} has no tool {tool}"), "code": "unknown_tool" }),
        ));
    };
    let effect = decl.get("effect").cloned().unwrap_or(Value::Null);
    let needed = if effect.as_str() == Some("read") {
        "api:read"
    } else {
        "api:write"
    };
    if !has_scope(&principal, needed) {
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({ "error": format!("This API token lacks the {needed} scope"), "code": "scope" }),
        ));
    }
    if json_len(&Value::Object(args.clone())) > MAX_ARGS_CHARS {
        return Ok(reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "The arguments are too large", "code": "too_large" }),
        ));
    }
    let ws = workspace_id(&principal);
    let prior = format!("approval:plugin-page:{user}");
    if confirm {
        audit(
            &db,
            &user,
            "permission_granted",
            "plugin_page",
            name,
            json!({ "op": "call_confirmed", "tool": tool, "effect": effect }),
        )
        .await?;
    }
    let out = call_tool(
        &state,
        &rt,
        &row,
        tool,
        &args,
        &user,
        ws,
        HostCallKind::Page,
        confirm.then_some(prior.as_str()),
        None,
    )
    .await;
    Ok(match out {
        Ok(result) => ok(json!({ "result": result })),
        Err(CallError::Approval(_)) => reply(
            StatusCode::CONFLICT,
            json!({ "error": format!("{tool} needs your confirmation"), "code": "approval_required", "tool": tool, "effect": effect }),
        ),
        Err(e) if denied_message(e.message()) => reply(
            StatusCode::FORBIDDEN,
            json!({ "error": e.message(), "code": "denied" }),
        ),
        Err(e) => {
            tracing::warn!(
                plugin = name,
                tool,
                err = e.message(),
                "plugin page call failed"
            );
            reply(
                StatusCode::BAD_GATEWAY,
                json!({ "error": format!("The call failed: {}", e.message()), "code": "call_failed" }),
            )
        }
    })
}

/// `POST /api/plugins/{name}/dashboards/{id}/widgets/{widget}`: one widget's data.
pub(crate) async fn widget(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    headers: HeaderMap,
) -> Out {
    let (name, id, wid) = (param(&p, "name"), param(&p, "id"), param(&p, "widget"));
    if !max_len(name, 50) || !max_len(id, 40) || !max_len(wid, 40) {
        return Err(invalid("params"));
    }
    if !principal.is_authenticated() {
        return Ok(auth_required());
    }
    if let Some(r) = cross_site(&state, &headers).await? {
        return Ok(r);
    }
    if !has_scope(&principal, "api:read") {
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({ "error": "This API token lacks the api:read scope", "code": "scope" }),
        ));
    }
    let user = user_id(&principal).to_owned();
    if let Err(retry) = limited(&format!("plugin-dashboard:{user}:{name}"), 48.0, 1.0) {
        return Ok(too_many("Too many widget requests; wait a moment", retry));
    }
    let rt = runtime(&state).await?;
    let found = ui::enabled_dashboard(&rt, name, id).await?;
    let picked = found.as_ref().and_then(|(row, d)| {
        let w = d
            .get("widgets")?
            .as_array()?
            .iter()
            .find(|w| w.get("id").and_then(Value::as_str) == Some(wid))?;
        let t = w.get("tool")?.as_str()?;
        (tool_effect(&row.manifest, t) == Some("read")).then(|| (row, w.clone(), t.to_owned()))
    });
    let Some((row, w, tool)) = picked else {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "No such widget", "code": "not_found" }),
        ));
    };
    let args = w
        .get("input")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let out = call_tool(
        &state,
        &rt,
        row,
        &tool,
        &args,
        &user,
        workspace_id(&principal),
        HostCallKind::Dashboard,
        None,
        None,
    )
    .await;
    Ok(match out {
        Ok(result) => {
            let network: Vec<String> = super::str_list(row.manifest.get("network"))
                .into_iter()
                .map(str::to_owned)
                .collect();
            let kind = w.get("type").and_then(Value::as_str).unwrap_or("");
            match ui::widget_data(&result, kind, &network).await {
                Ok(data) => ok(json!({ "data": data, "at": super::now_iso() })),
                Err(error) => reply(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({ "error": error, "code": "widget_invalid" }),
                ),
            }
        }
        Err(CallError::Approval(_)) => reply(
            StatusCode::CONFLICT,
            json!({ "error": format!("Your permission rules ask before {tool} runs; a dashboard cannot ask"), "code": "approval_required" }),
        ),
        Err(e) if denied_message(e.message()) => reply(
            StatusCode::FORBIDDEN,
            json!({ "error": e.message(), "code": "denied" }),
        ),
        Err(e) => {
            tracing::warn!(
                plugin = name,
                tool,
                err = e.message(),
                "plugin dashboard widget failed"
            );
            reply(
                StatusCode::BAD_GATEWAY,
                json!({ "error": format!("The widget's tool failed: {}", e.message()), "code": "call_failed" }),
            )
        }
    })
}

fn personal_only() -> axum::response::Response {
    reply(
        StatusCode::CONFLICT,
        json!({ "error": "Protected plugin tools currently require a personal workspace." }),
    )
}

/// `^[A-Za-z0-9_-]{1,64}$`.
fn tool_name_ok(t: &str) -> bool {
    (1..=64).contains(&t.len())
        && t.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// `GET /api/plugins/{name}/protected`: the host-rendered tools.
pub(crate) async fn protected_view(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
) -> Out {
    let name = param(&p, "name");
    if !name_ok(name) {
        return Err(invalid("params"));
    }
    if let Some(r) = user_denied(&state, &principal, &method, &headers, "api:read").await? {
        return Ok(r);
    }
    if is_shared(&principal) {
        return Ok(personal_only());
    }
    let rt = runtime(&state).await?;
    let db = db(&state)?;
    let row = match find_row(&rt, name).await? {
        Some(r) if r.enabled && run_problem(&rt, &r.name).await.is_none() => r,
        _ => {
            return Ok(reply(
                StatusCode::NOT_FOUND,
                json!({ "error": "This plugin is not enabled or needs content review." }),
            ));
        }
    };
    if protection::view_of(&db, &row).await?["needsReview"] == Value::Bool(true) {
        return Ok(reply(
            StatusCode::CONFLICT,
            json!({ "error": "This package was updated. An admin must renew its Data access approval; saved protected records are retained.", "code": "data_approval_stale" }),
        ));
    }
    let id = server_id(&row.name);
    let tools: Vec<Value> = rt
        .servers
        .tools()
        .into_iter()
        .filter(|t| t.server_id == id)
        .filter_map(|t| {
            let decl = declared_tool(&row.manifest, &t.name)?;
            let schema = if t.input_schema.is_null() {
                json!({ "type": "object", "properties": {} })
            } else {
                t.input_schema.clone()
            };
            Some(json!({
                "name": t.name,
                "description": decl.get("description").filter(|d| !d.is_null()).cloned().unwrap_or_else(|| t.name.clone().into()),
                "effect": decl.get("effect"),
                "inputSchema": schema,
            }))
        })
        .collect();
    let tools = Value::Array(tools);
    if json_len(&tools) > 2_000_000 {
        return Ok(reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "This plugin\u{2019}s tool schemas are too large for the protected view. Use the existing chat for its tools." }),
        ));
    }
    Ok(ok(json!({
        "name": row.name,
        "title": row.manifest.get("title"),
        "level": protection::package_level(&db, &row).await?,
        "tools": tools,
    })))
}

/// `POST /api/plugins/{name}/protected/call/{tool}`.
pub(crate) async fn protected_call(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(p): Path<Params>,
    method: Method,
    headers: HeaderMap,
    bytes: Bytes,
) -> Out {
    let (name, tool) = (param(&p, "name"), param(&p, "tool"));
    if !name_ok(name) || !tool_name_ok(tool) {
        return Err(invalid("params"));
    }
    let (args, confirm) = call_body(&bytes)?;
    let rt = runtime(&state).await?;
    let row = find_row(&rt, name).await?;
    let effect = row
        .as_ref()
        .and_then(|r| tool_effect(&r.manifest, tool))
        .map(str::to_owned);
    let scope = if effect.as_deref() == Some("read") {
        "api:read"
    } else {
        "api:write"
    };
    if let Some(r) = user_denied(&state, &principal, &method, &headers, scope).await? {
        return Ok(r);
    }
    if is_shared(&principal) {
        return Ok(personal_only());
    }
    let row = match row {
        Some(r) if r.enabled && effect.is_some() && run_problem(&rt, &r.name).await.is_none() => r,
        _ => {
            return Ok(reply(
                StatusCode::NOT_FOUND,
                json!({ "error": "This plugin tool is unavailable." }),
            ));
        }
    };
    let db = db(&state)?;
    if protection::view_of(&db, &row).await?["needsReview"] == Value::Bool(true) {
        return Ok(reply(
            StatusCode::CONFLICT,
            json!({ "error": "Renew this package\u{2019}s Data access approval before running protected tools.", "code": "data_approval_stale" }),
        ));
    }
    if json_len(&Value::Object(args.clone())) > MAX_ARGS_CHARS {
        return Ok(reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "The tool arguments are too large." }),
        ));
    }
    let user = user_id(&principal).to_owned();
    if limited(&format!("protected-plugin:{user}:{}", row.name), 20.0, 2.0).is_err() {
        return Ok(reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "Wait a moment before running another tool." }),
        ));
    }
    let prior = format!("approval:protected-plugin:{user}");
    let out = call_tool(
        &state,
        &rt,
        &row,
        tool,
        &args,
        &user,
        workspace_id(&principal),
        HostCallKind::Native,
        confirm.then_some(prior.as_str()),
        None,
    )
    .await;
    Ok(match out {
        Ok(result) => {
            if confirm {
                package_audit(
                    &db,
                    &user,
                    "protected_call_confirmed",
                    &row.name,
                    json!({ "tool": tool, "effect": effect }),
                )
                .await?;
            }
            ok(json!({ "result": result }))
        }
        Err(CallError::Approval(_)) => reply(
            StatusCode::CONFLICT,
            json!({ "error": "Confirm this action to continue.", "code": "approval_required", "effect": effect }),
        ),
        Err(e) => {
            tracing::warn!(plugin = %row.name, tool, "Protected plugin call failed");
            reply(StatusCode::BAD_GATEWAY, json!({ "error": e.message() }))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_and_names() {
        assert_eq!(call_body(b"{}").unwrap(), (Map::new(), false));
        let (a, c) = call_body(br#"{"args":{"x":1},"confirm":true}"#).unwrap();
        assert_eq!((a["x"].clone(), c), (json!(1), true));
        for bad in [
            &b""[..],
            b"null",
            br#"{"args":[]}"#,
            br#"{"confirm":"yes"}"#,
        ] {
            assert!(call_body(bad).is_err());
        }
        assert!(tool_name_ok("read_url"));
        assert!(!tool_name_ok("a.b"));
        assert!(!tool_name_ok(""));
        assert!(denied_message("Permission denied for mcp.x"));
        assert!(denied_message("token REVOKED"));
        assert!(!denied_message("boom"));
    }
}
