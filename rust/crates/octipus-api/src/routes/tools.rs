//! `POST /api/tools/{toolId}/tools/{toolName}/execute`
//! (src/api/routes/tools.ts): any registered tool function run directly over
//! the API. The groups are the ones a native turn builds
//! ([`crate::turn_tools::direct_call`]), run through the tool middleware of
//! [`octipus_tools::middleware::dispatch`] with the account's execution
//! environment and the in-process plugins' `tool:before`/`tool:after` hooks.
//!
//! As Node: 401 without a user, 403 for a non-admin outside the general
//! agent's tools, then 200 `{error:"Tool '<id>__<name>' not found"}` for an
//! unknown or off tool, then the call. A trusted JavaScript extension
//! (`extensions.trusted`, `OCTIPUS_TRUSTED_EXTENSIONS`) may hold `octi.hook`
//! on the dispatch, and this server never runs JavaScript (D14): such an
//! install's calls fail closed with [`EXTENSION_HOOKS_REFUSAL`].

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::IntoResponse;
use octipus_tools::egress_policy::{self, EgressPolicy};
use octipus_tools::middleware::DispatchError;
use octipus_tools::shell::kubeconfig::CliKubeconfig;
use octipus_tools::shell::sandbox::{CliRuntime, SandboxMode};
use octipus_tools::{Shell, ShellConfig, WorkspaceConfig};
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

/// Why a call is refused while a trusted JavaScript extension is configured.
pub(crate) const EXTENSION_HOOKS_REFUSAL: &str = "trusted JavaScript extension hooks may guard this install's tools, and this server does not run JavaScript; move them to an in-process plugin";

/// A trusted JavaScript extension is configured (`extensions.trusted`,
/// `OCTIPUS_TRUSTED_EXTENSIONS`; only a trusted one may `octi.hook`).
pub(crate) fn trusted_extensions(
    native: &Native,
    service: &std::collections::HashMap<String, Value>,
) -> bool {
    let trusted_setting = service
        .get("extensions.trusted")
        .is_some_and(|t| t.as_array().is_none_or(|a| !a.is_empty()));
    trusted_setting
        || native
            .settings()
            .env()
            .get("OCTIPUS_TRUSTED_EXTENSIONS")
            .is_some_and(|v| v.split(',').any(|s| !s.trim().is_empty()))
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
pub(crate) fn shell_config(service: &std::collections::HashMap<String, Value>) -> ShellConfig {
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
        heavy: heavy_limits(service),
    }
}

/// `agent.heavyCommand*` (#92).
pub(crate) fn heavy_limits(
    service: &std::collections::HashMap<String, Value>,
) -> octipus_tools::heavy::HeavyLimits {
    octipus_tools::heavy::HeavyLimits::from_settings(
        |k| service.get(k).and_then(Value::as_u64),
        &std::env::home_dir().unwrap_or_else(std::env::temp_dir),
    )
}

/// The shell group as an agent turn gets it: under the install's egress
/// policy (`security.egressPolicy`, judged as tool `shell`) and with the
/// approved kubeconfigs (`security.cliKubeconfigs`). A policy that does not
/// parse leaves the group plain, as Node's `getEgressPolicy` falls back.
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

/// Raw scripts in a standalone browser page require an administrator.
pub(crate) fn browser_script_admin_only(id: &str, name: &str) -> bool {
    id == "browser" && matches!(name, "evaluate" | "browser__evaluate")
}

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
            || browser_script_admin_only(id, name)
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
    let workspace_id = match &principal.workspace {
        Some(Workspace::Personal { id }) => Some(id.clone()),
        _ => None,
    };
    let agent = format!("api-{}", now_base36());
    let turn = crate::turn_tools::Turn {
        agent: crate::turn_tools::AgentRef::Fixed(agent.clone()),
        user_id: user.id.clone(),
        session_id: String::new(),
        workspace_id,
        role: "general".into(),
        root: false,
        topic: Some("api".into()),
        model_name: Some("api".into()),
        funding: Some("own".into()),
        trigger: "user".into(),
        asked: crate::turn_tools::Asked::Nobody,
        companion_revision: None,
    };
    let not_found = || Reply::ok(json!({"error":format!("Tool '{id}__{name}' not found")}));
    let failed = |message: &str, status, code| {
        Reply::status(
            status,
            json!({ "error": format!("Tool execution failed: {message}"), "code": code }),
        )
    };
    // `findTool` first: an unknown tool is answered before anything runs.
    let outcome = if trusted_extensions(native, &settings.service) {
        // Refused, but only once the tool is known to exist (Node checks
        // the registry before the dispatch's hooks run).
        crate::turn_tools::direct_exists(state, native, &settings, turn, id, name)
            .await
            .map_err(Failure::internal)?
            .then(|| Err(DispatchError::NotExecuted(EXTENSION_HOOKS_REFUSAL.into())))
    } else {
        crate::turn_tools::direct_call(state, native, &settings, turn, id, name, args.clone())
            .await
            .map_err(Failure::internal)?
    };
    Ok(match outcome {
        None => not_found(),
        Some(Ok(result)) => Reply::ok(json!({ "result": result })),
        Some(Err(DispatchError::ApprovalBlocked(m))) => {
            failed(&m, StatusCode::CONFLICT, "approval_required")
        }
        Some(Err(err)) => failed(
            err.message(),
            StatusCode::BAD_REQUEST,
            "tool_execution_failed",
        ),
    })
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
