//! `POST /api/tools/{filesystem,shell}/tools/:toolName/execute`
//! (src/api/routes/tools.ts): a filesystem or shell function run directly
//! over the API, through the tool middleware of
//! [`octipus_tools::middleware::dispatch`]. Every other tool id and every
//! other `/api/tools` route stays with Node.
//!
//! Requests Node answers instead (decided before the pipeline): an
//! `Idempotency-Key` (the replay store is Node's), a body that is not plain
//! JSON, a percent escape in the path, any install with execution
//! environments configured (they change the workspace root, the approval
//! route and the handlers; not ported), and any install where Node may run
//! `tool:before`/`tool:after` subscribers besides the run log (their deny,
//! rewrite and redaction are not ported; see [`node_hooks`]). For `shell`
//! also: an active egress policy that does not parse. An active policy and
//! approved kubeconfigs (`security.cliKubeconfigs`) run natively (see
//! [`shell`]; scenario `shell-native`).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::IntoResponse;
use octipus_tools::egress_policy::{self, EgressPolicy};
use octipus_tools::middleware::{Caller, DispatchError, dispatch};
use octipus_tools::permissions::Rules;
use octipus_tools::shell::kubeconfig::CliKubeconfig;
use octipus_tools::shell::sandbox::{CliRuntime, SandboxMode};
use octipus_tools::{Filesystem, Shell, ShellConfig, ToolContext, ToolGroup, WorkspaceConfig};
use serde_json::{Map, Value, json};

use super::notes::body_object;
use crate::AppState;
use crate::pipeline::{Failure, Native, Principal, Reply, Workspace};

/// The direct tool route reads its request body regardless of tool availability.
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    if *method != Method::POST {
        return false;
    }
    let parts: Vec<_> = rest.split('/').collect();
    matches!(parts.as_slice(), ["", group, "tools", name, "execute"] if !group.is_empty() && !name.is_empty())
}

/// Whether Node may hold extension hooks on the tool dispatch: a trusted
/// extension (`extensions.trusted`, `OCTIPUS_TRUSTED_EXTENSIONS`; only a
/// trusted one may `octi.hook`) or an enabled in-process plugin. A failed
/// lookup counts as hooked.
// ponytail: any trusted path or enabled in-process row hands the route to
// Node, hook or not; read the hook registry once hooks run natively (32fc2637).
pub(crate) async fn node_hooks(
    native: &Native,
    service: &std::collections::HashMap<String, Value>,
) -> bool {
    let trusted_setting = service
        .get("extensions.trusted")
        .is_some_and(|t| t.as_array().is_none_or(|a| !a.is_empty()));
    let trusted_env = native
        .settings()
        .env()
        .get("OCTIPUS_TRUSTED_EXTENSIONS")
        .is_some_and(|v| v.split(',').any(|s| !s.trim().is_empty()));
    if trusted_setting || trusted_env {
        return true;
    }
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM plugin_packages WHERE enabled AND manifest->>'runtime' = 'in-process')",
    )
    .fetch_one(&native.db)
    .await
    .unwrap_or(true)
}

/// `workspace.*` of the runtime config.
pub(crate) fn workspace_config(
    service: &std::collections::HashMap<String, Value>,
) -> WorkspaceConfig {
    let s = |k: &str| {
        service
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    WorkspaceConfig {
        root_path: s("workspace.rootPath"),
        additional_paths: service
            .get("workspace.additionalPaths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        session_folders: service.get("workspace.sessionFolders") != Some(&Value::Bool(false)),
    }
}

/// `security.*` the shell reads, with `workspace.*`.
fn shell_config(service: &std::collections::HashMap<String, Value>) -> ShellConfig {
    let s = |k: &str| service.get(k).and_then(Value::as_str);
    ShellConfig {
        workspace: workspace_config(service),
        sandbox_mode: SandboxMode::from_setting(s("security.shellSandbox")),
        ssh_agent: service.get("security.shellSshAgent") == Some(&Value::Bool(true)),
        cli_runtimes: service
            .get("security.cliRuntimes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some(CliRuntime {
                    name: e.get("name")?.as_str()?.to_owned(),
                    path: e.get("path")?.as_str()?.to_owned(),
                    resolved_path: e.get("resolvedPath")?.as_str()?.to_owned(),
                })
            })
            .collect(),
    }
}

/// The shell group as an agent turn gets it: under the install's egress
/// policy (`security.egressPolicy`, judged as tool `shell`) and with the
/// approved kubeconfigs (`security.cliKubeconfigs`). A policy that does not
/// parse leaves the group plain; `to_node` hands such installs to Node.
pub(crate) fn shell(
    service: &std::collections::HashMap<String, Value>,
    db: &sqlx::PgPool,
) -> Shell {
    let mut group =
        Shell::new(shell_config(service)).with_cli_kubeconfigs(cli_kubeconfigs(service));
    // The `octipus` executable is the egress bridge launcher.
    if let Ok(exe) = std::env::current_exe() {
        group = group.with_bridge_launcher(exe);
    }
    let policy = service
        .get("security.egressPolicy")
        .and_then(|v| serde_json::from_value::<EgressPolicy>(v.clone()).ok());
    match policy.and_then(|p| egress_policy::judge(&p, "shell", "shell", Some(db.clone()))) {
        Some(judge) => group.with_egress(judge),
        None => group,
    }
}

/// `security.cliKubeconfigs` entries that carry every field.
fn cli_kubeconfigs(service: &std::collections::HashMap<String, Value>) -> Vec<CliKubeconfig> {
    service
        .get("security.cliKubeconfigs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let f = |k: &str| e.get(k)?.as_str().map(str::to_owned);
            Some(CliKubeconfig {
                user_id: f("userId")?,
                path: f("path")?,
                resolved_path: f("resolvedPath")?,
                context: f("context")?,
            })
        })
        .collect()
}

/// `Date.now().toString(36)`.
fn now_base36() -> String {
    let mut n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut out = Vec::new();
    loop {
        let d = u32::try_from(n % 36).unwrap_or(0);
        out.push(char::from_digit(d, 36).unwrap_or('0'));
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.iter().rev().collect()
}

/// Direct execution for one authenticated tool call.
pub(crate) async fn execute(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((id, name)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<axum::response::Response, Failure> {
    let b = body_object(&bytes)?;
    let args = match b.get("args") {
        None => Map::new(),
        Some(Value::Object(args)) => args.clone(),
        Some(_) => return Err(Failure::Validation("body".into())),
    };
    let Some(user) = principal.user.clone() else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({"error":"Authentication required"}),
        )
        .into_response());
    };
    let db = state.db()?.clone();
    let fingerprint = json!({"toolId":id,"toolName":name,"body":b});
    super::sessions::idempotent::run(
        &db,
        &headers,
        &user.id,
        "tools.execute",
        &fingerprint,
        || {
            let (state, principal, id, name, args) = (
                state.clone(),
                principal.clone(),
                id.clone(),
                name.clone(),
                args.clone(),
            );
            async move { execute_group(&state, &principal, &id, &name, &args).await }
        },
    )
    .await
}

#[allow(clippy::too_many_lines)]
async fn execute_group(
    state: &Arc<AppState>,
    principal: &Principal,
    id: &str,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Reply, Failure> {
    let Some(user) = &principal.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({"error":"Authentication required"}),
        ));
    };
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    if !user.is_admin
        && (id.starts_with("mcp")
            || !super::roles::general_tool_ids(&native.db)
                .await?
                .iter()
                .any(|g| g == id))
    {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({"error":"Admin access required"}),
        ));
    }
    let settings = native
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("settings unavailable"))?;
    let policy = settings.service.get("security.egressPolicy");
    let policy_unreadable = policy.is_some_and(|p| {
        super::settings_host::egress_policy_active(p)
            && serde_json::from_value::<EgressPolicy>(p.clone()).is_err()
    });
    let environment_grants = settings
        .service
        .get("security.executionEnvironments")
        .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()));
    if policy_unreadable || environment_grants || node_hooks(native, &settings.service).await {
        return Ok(Reply::status(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":"Direct tool policy unavailable"}),
        ));
    }
    let workspace_id = match &principal.workspace {
        Some(Workspace::Personal { id }) => Some(id.clone()),
        _ => None,
    };
    let group: Option<Arc<dyn ToolGroup>> = match id {
        "filesystem" => Some(Arc::new(Filesystem::new(workspace_config(
            &settings.service,
        )))),
        "shell" => Some(Arc::new(shell(&settings.service, &native.db))),
        _ => {
            let turn = crate::turn_tools::Turn {
                agent: crate::turn_tools::AgentRef::Fixed(format!("api-{}", now_base36())),
                user_id: user.id.clone(),
                session_id: String::new(),
                workspace_id: workspace_id.clone(),
                role: "general".into(),
                root: false,
                topic: Some("api".into()),
                model_name: Some("api".into()),
                funding: Some("own".into()),
                trigger: "user".into(),
            };
            crate::turn_tools::direct_group(state, native, &settings, &turn, id)
                .await
                .map_err(Failure::internal)?
        }
    };
    let not_found = || Reply::ok(json!({"error":format!("Tool '{id}__{name}' not found")}));
    let Some(group) = group else {
        return Ok(not_found());
    };
    if !group.handlers().iter().any(|h| h.name == name) {
        return Ok(not_found());
    }
    // `workspaceSegment`: the personal workspace's stored `files_dir`.
    let segment = match &principal.workspace {
        Some(Workspace::Personal { id }) => {
            sqlx::query_scalar::<_, String>(
                "SELECT files_dir FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid",
            )
            .bind(id)
            .bind(&user.id)
            .fetch_optional(&native.db)
            .await?
        }
        _ => None,
    };
    let mut metadata = Map::new();
    metadata.insert("source".into(), Value::from("mcp-bridge"));
    metadata.insert("isSystemUser".into(), Value::Bool(user.id == "system"));
    let caller = Caller {
        agent_id: format!("api-{}", now_base36()),
        user_id: user.id.clone(),
        session_id: String::new(),
        workspace_id: workspace_id.clone(),
        role: "general".into(),
        root: false,
        attended: Some(false),
        trigger: "user".into(),
        metadata,
        // No session: no companion grant can apply.
        companion_maintenance: None,
        // Node's `/api/tools` runs `BaseTool` alone: no flow guard.
        flow: None,
        environment: None,
        environment_now: None,
        space: None,
    };
    let ctx = ToolContext {
        agent_id: caller.agent_id.clone(),
        user_id: user.id.clone(),
        session_id: String::new(),
        topic: Some("api".into()),
        role: "general".into(),
        project_path: None,
        workspace_segment: segment,
        workspace_id,
        ..ToolContext::default()
    };
    let rules = Rules::from_setting(Some(&settings.permission_rules));
    match dispatch(&native.db, &rules, &group, name, args, &caller, &ctx).await {
        Ok(result) => Ok(Reply::ok(json!({ "result": result }))),
        Err(err) => {
            let (status, code) = match err {
                DispatchError::ApprovalBlocked(_) => (StatusCode::CONFLICT, "approval_required"),
                _ => (StatusCode::BAD_REQUEST, "tool_execution_failed"),
            };
            Ok(Reply::status(
                status,
                json!({ "error": format!("Tool execution failed: {}", err.message()), "code": code }),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kubeconfig_entries_require_all_string_fields_without_losing_other_users() {
        let valid = json!({
            "userId": "admin", "path": "/approved/config",
            "resolvedPath": "/real/config", "context": "dev"
        });
        let mut entries = vec![valid.clone()];
        for field in ["userId", "path", "resolvedPath", "context"] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            entries.push(missing);
            for value in [Value::Null, json!(false), json!(42), json!([])] {
                let mut invalid = valid.clone();
                invalid[field] = value;
                entries.push(invalid);
            }
        }
        let mut other = valid;
        other["userId"] = json!("member");
        entries.push(other);
        let service =
            std::collections::HashMap::from([("security.cliKubeconfigs".into(), json!(entries))]);
        let parsed = cli_kubeconfigs(&service);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].user_id, "admin");
        assert_eq!(parsed[1].user_id, "member");
        assert_eq!(parsed[0].path, "/approved/config");
        assert_eq!(parsed[0].resolved_path, "/real/config");
        assert_eq!(parsed[0].context, "dev");
        for value in [Value::Null, json!({}), json!(false), json!([])] {
            let service =
                std::collections::HashMap::from([("security.cliKubeconfigs".into(), value)]);
            assert!(cli_kubeconfigs(&service).is_empty());
        }
        assert!(cli_kubeconfigs(&std::collections::HashMap::new()).is_empty());
    }

    #[test]
    fn only_the_native_execute_routes_read_their_body() {
        assert!(reads_body(&Method::POST, "/shell/tools/run/execute"));
        assert!(reads_body(&Method::POST, "/shellx/tools/run/execute"));
        assert!(!reads_body(&Method::POST, "/shell/tools//execute"));
        assert!(reads_body(
            &Method::POST,
            "/filesystem/tools/read_file/execute"
        ));
        for rest in [
            "/filesystem/tools//execute",
            "/filesystem/tools/a/b/execute",
            "/filesystem",
        ] {
            assert!(!reads_body(&Method::POST, rest), "{rest}");
        }
        assert!(!reads_body(
            &Method::GET,
            "/filesystem/tools/read_file/execute"
        ));
        let t = now_base36();
        assert!(
            t.len() >= 8
                && t.chars()
                    .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        );
    }
}
