//! The `plugin_dev` tool group (src/tools/plugin-dev/index.ts): creator mode,
//! sandboxed. An agent writes a `package` plugin in its workspace, checks it
//! and installs it disabled for an admin to review and enable. No tool
//! enables or approves a plugin.
//!
//! Not ported: `plugin_api` does not derive the manifest's JSON schema from
//! the manifest schema (the Rust schema is a validator, not a schema
//! emitter) nor answer `needs` (the capability pre-flight); it returns the
//! constants the contract is built from and points at docs/PLUGIN-PACKAGES.md.

use std::path::Path;
use std::sync::Arc;

use octipus_plugins::manifest::{
    PLUGIN_EVENT_TYPES, PLUGIN_HOST_SCOPES, PLUGIN_PACKAGE_API_VERSION, PLUGIN_TOOL_EFFECTS,
};
use octipus_plugins::service::{IN_PROCESS_REFUSAL, InstallOptions};
use octipus_tools::environment::Backend;
use octipus_tools::filesystem::resolve_for_read;
use octipus_tools::paths::{is_inside, resolve};
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{
    Handler, ToolContext, ToolError, ToolGroup, WorkspaceConfig, parameter_schema,
};
use serde_json::{Map, Value, json};

use super::route::{block, failed, string_of};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;

const ID: &str = "plugin_dev";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "Read the plugin contract and templates, and validate a plugin directory",
        default_level: Level::Allow,
        dangerous: false,
    },
    // A package that runs code on this host, once an admin enables it: asked every time.
    Permission {
        action: "write",
        description: "Install a plugin package from your workspace, disabled, for an admin to review and enable",
        default_level: Level::Ask,
        dangerous: true,
    },
];

/// `src/plugins/templates`, one entry per file.
const TEMPLATES: &[(&str, &[(&str, &str)])] = &[
    (
        "guided-connection",
        &[
            (
                "form-fields.js",
                include_str!("plugin_templates/guided-connection/form-fields.js"),
            ),
            (
                "host-client.mjs",
                include_str!("plugin_templates/guided-connection/host-client.mjs"),
            ),
            (
                "octipus-plugin.json",
                include_str!("plugin_templates/guided-connection/octipus-plugin.json"),
            ),
            (
                "server.mjs",
                include_str!("plugin_templates/guided-connection/server.mjs"),
            ),
        ],
    ),
    (
        "tool-only",
        &[
            (
                "octipus-plugin.json",
                include_str!("plugin_templates/tool-only/octipus-plugin.json"),
            ),
            (
                "server.mjs",
                include_str!("plugin_templates/tool-only/server.mjs"),
            ),
        ],
    ),
    (
        "with-command",
        &[
            (
                "octipus-plugin.json",
                include_str!("plugin_templates/with-command/octipus-plugin.json"),
            ),
            (
                "server.mjs",
                include_str!("plugin_templates/with-command/server.mjs"),
            ),
        ],
    ),
    (
        "with-schedule",
        &[
            (
                "octipus-plugin.json",
                include_str!("plugin_templates/with-schedule/octipus-plugin.json"),
            ),
            (
                "server.mjs",
                include_str!("plugin_templates/with-schedule/server.mjs"),
            ),
        ],
    ),
    (
        "with-store",
        &[
            (
                "octipus-plugin.json",
                include_str!("plugin_templates/with-store/octipus-plugin.json"),
            ),
            (
                "server.mjs",
                include_str!("plugin_templates/with-store/server.mjs"),
            ),
        ],
    ),
];

pub(crate) struct PluginDev {
    state: Arc<AppState>,
    workspace: WorkspaceConfig,
    /// `<publicLinkBase>/admin/plugins`.
    admin_page: String,
    handlers: Vec<Handler>,
}

impl PluginDev {
    pub(crate) fn new(
        state: Arc<AppState>,
        workspace: WorkspaceConfig,
        admin_page: String,
    ) -> Self {
        let path = |d| ("path", "string", d, true, None);
        let handlers = vec![
            Handler {
                name: "plugin_api",
                description: "The live contract for writing an Octipus plugin package: the manifest rules, tool effects, event types, host scopes, the templates, and whether you may install (youCanInstall).",
                parameters: parameter_schema(&[]),
                permission_action: "read",
            },
            Handler {
                name: "plugin_template",
                description: "Without name: the plugin templates (tool-only, with-schedule, with-command, …). With name: that template's files (path → text), a complete valid package. Write each file into a new directory of your workspace with the filesystem tool, then rename the package (manifest \"name\", and NAME in server.mjs) and edit it.",
                parameters: parameter_schema(&[(
                    "name",
                    "string",
                    "The template to read; leave out to list them",
                    false,
                    None,
                )]),
                permission_action: "read",
            },
            Handler {
                name: "plugin_validate",
                description: "Validate a plugin package directory in your workspace or approved environment folders without installing it: the manifest against the contract, its contributions, the tree (no links or special files, size), and that the files its server starts from are in the package. Returns every problem at once, warnings, and the content hash an install would record.",
                parameters: parameter_schema(&[path(
                    "The plugin directory (holding octipus-plugin.json), as you wrote it with the filesystem tool",
                )]),
                permission_action: "read",
            },
            Handler {
                name: "plugin_install",
                description: "Install a validated plugin package (runtime \"package\") from your workspace. It is installed DISABLED: Octipus does not start it until an admin reviews its content hash on the admin page and enables it — tell the user that. Asks the user for approval; only an admin's agent may install. Never installs runtime \"in-process\". With upgrade: true it replaces a package an agent of the same user installed (disabled again); never one a person or another user's agent installed, nor the name of a plugin shipped with Octipus.",
                parameters: parameter_schema(&[
                    path("The plugin directory in your workspace or approved environment folders"),
                    (
                        "upgrade",
                        "boolean",
                        "Replace the installed version of a package an agent installed",
                        false,
                        None,
                    ),
                ]),
                permission_action: "write",
            },
        ];
        Self {
            state,
            workspace,
            admin_page,
            handlers,
        }
    }

    fn data_root(&self) -> String {
        resolve(&[if self.workspace.root_path.is_empty() {
            "./workspace"
        } else {
            &self.workspace.root_path
        }])
    }

    /// `workspacePackageDir`: the directory an agent names, inside its own
    /// workspace or an approved environment folder, never protected data.
    fn package_dir(&self, raw: Option<&Value>, ctx: &ToolContext) -> Result<String, ToolError> {
        let refuse = |m: String| ToolError::NotExecuted(m);
        let raw = match raw {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                octipus_models::js::trim(s).to_owned()
            }
            _ => {
                return Err(refuse(
                    "path: the plugin directory in your workspace".into(),
                ));
            }
        };
        if ctx
            .environment
            .as_ref()
            .is_some_and(|e| e.backend == Backend::Ssh)
        {
            return Err(refuse("Your files are in a remote environment; plugin tools read the Octipus host's workspace only. Write the plugin in a session without a remote environment.".into()));
        }
        let (path, root) = resolve_for_read(&self.workspace, ctx, &raw)?;
        let real = |p: &str| {
            std::fs::canonicalize(p)
                .map_or_else(|_| resolve(&[p]), |c| c.to_string_lossy().into_owned())
        };
        let data = self.data_root();
        let own = real(&resolve(&[&data, "users", &ctx.user_id, "workspaces"]));
        let approved: Vec<String> = ctx
            .environment
            .iter()
            .flat_map(|e| e.roots.iter())
            .map(|r| real(r))
            .collect();
        let stores = [
            "plugin-packages",
            "plugin-data",
            "plugin-downloads",
            "plugin-run",
        ]
        .map(|d| real(&resolve(&[&data, d])));
        check_source(
            &raw,
            &Layout {
                dir: real(&path),
                workspace: real(&root),
                own,
                users: real(&resolve(&[&data, "users"])),
                spaces: vec![real(&resolve(&[&data, "spaces"]))],
                approved,
                stores: stores.to_vec(),
            },
        )
        .map_err(refuse)
    }

    async fn is_admin(&self, user: &str) -> bool {
        let Ok(db) = self.state.db() else {
            return false;
        };
        is_uuid(user)
            && sqlx::query_scalar::<_, bool>(
                "SELECT is_admin AND is_active FROM users WHERE id = $1::uuid",
            )
            .bind(user)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    fn api(&self, can_install: bool) -> Value {
        json!({
            "dataAccess": {
                "guide": "docs/PLUGIN-DATA-ACCESS.md", "settings": "/admin/plugins",
                "instruction": "Check Data access before proposing package changes. Keep the real classification and existing conversation.",
            },
            "apiVersion": PLUGIN_PACKAGE_API_VERSION,
            "manifestFile": "octipus-plugin.json",
            "guide": "docs/PLUGIN-PACKAGES.md",
            "runtimes": ["package"],
            "toolEffects": PLUGIN_TOOL_EFFECTS,
            "eventTypes": PLUGIN_EVENT_TYPES,
            "hostScopes": PLUGIN_HOST_SCOPES,
            "templates": template_list(),
            "youCanInstall": can_install,
            "adminPage": self.admin_page,
        })
    }

    #[allow(clippy::too_many_lines)] // Node's refusals, in Node's order
    async fn install(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let dir = self.package_dir(args.get("path"), ctx)?;
        if ctx.in_space {
            return Err(ToolError::NotExecuted(
                "Plugins are installed for the whole server; not from a shared space.".into(),
            ));
        }
        let refused = |error: &str, problems: &[String]| {
            let mut out = json!({ "installed": false, "error": error });
            if !problems.is_empty() {
                out["problems"] = json!(problems);
            }
            Ok(out)
        };
        if !self.is_admin(&ctx.user_id).await {
            return refused(
                "Only an admin can install plugins. The package is ready in your workspace: ask an admin to install it (Admin → Plugin packages, or POST /api/plugin-packages { \"path\": … }) and review its content hash before enabling it.",
                &[],
            );
        }
        let rt = self
            .state
            .plugins()
            .await
            .map_err(|e| failed(e.to_string()))?;
        let svc = &rt.svc;
        let sql = |e: octipus_plugins::service::PluginPackageError| failed(e.message);
        let validation = svc.validate_directory(Path::new(&dir)).await.map_err(sql)?;
        if validation.problems.iter().any(|p| p == IN_PROCESS_REFUSAL) {
            return refused(IN_PROCESS_REFUSAL, &[]);
        }
        let Some(name) = validation.name.clone().filter(|_| validation.ok()) else {
            return refused(
                "The package does not validate; fix every problem and run plugin_validate again",
                &validation.problems,
            );
        };
        let upgrade = args.get("upgrade") == Some(&Value::Bool(true));
        let current = svc.find_row(&name).await.map_err(sql)?;
        if let Some(c) = current.as_ref().filter(|_| !upgrade) {
            return refused(
                &format!(
                    "{name} is already installed (version {}); pass upgrade: true to replace it",
                    c.version
                ),
                &[],
            );
        }
        if current.is_none() && upgrade {
            return refused(
                &format!("{name} is not installed; install it without upgrade"),
                &[],
            );
        }
        if svc.is_bundled_name(&name) {
            return refused(
                &format!(
                    "{name} is the name of a plugin shipped with Octipus; an agent may not take it. Choose another name."
                ),
                &[],
            );
        }
        if current.is_some() {
            match svc.agent_authorship(&name).await.map_err(sql)? {
                None => {
                    return refused(
                        &format!(
                            "{name} was installed by a person; an agent may replace only a package an agent installed. Choose another name."
                        ),
                        &[],
                    );
                }
                Some(u) if u != ctx.user_id => {
                    return refused(
                        &format!(
                            "{name} was installed by another user's agent; an agent may replace only a package installed by an agent of the same user. Choose another name."
                        ),
                        &[],
                    );
                }
                Some(_) => {}
            }
        }
        let session = is_uuid(&ctx.session_id).then(|| ctx.session_id.clone());
        let opts = InstallOptions {
            upgrade: current.is_some(),
            // The install reads and checks its own copy of what the agent may still change.
            require_runtime: Some("package".into()),
            expect_name: Some(name.clone()),
            expect_version: validation.version.clone(),
            authored_by: Some(json!({
                "kind": "agent", "userId": ctx.user_id, "sessionId": session,
                "agentId": Some(ctx.agent_id.as_str()).filter(|a| !a.is_empty()),
            })),
            ..InstallOptions::default()
        };
        match svc
            .install_from_directory(Path::new(&dir), &ctx.user_id, &opts)
            .await
        {
            Ok((row, warnings)) => {
                crate::routes::plugin_host::revoke_plugin_tokens(&row.name);
                let mut all: Vec<String> = validation
                    .warnings
                    .into_iter()
                    .filter(|w| !w.contains("is installed (version"))
                    .collect();
                all.extend(warnings);
                Ok(json!({
                    "installed": true, "name": row.name, "version": row.version, "enabled": false,
                    "upgraded": current.is_some(), "contentHash": row.content_hash.clone().unwrap_or_default(),
                    "signedBy": row.signed_by, "warnings": all,
                    "review": format!(
                        "Installed disabled. Continue in the guided setup: {}?setup={}. Choose resources, review the access once, and run its setup check. Private local use does not require signing keys or marketplace publication.",
                        self.admin_page, urlencoding_name(&row.name)
                    ),
                }))
            }
            Err(e) => {
                let many =
                    e.problems.len() > 1 || e.problems.first().is_some_and(|p| *p != e.message);
                refused(&e.message, if many { &e.problems } else { &[] })
            }
        }
    }
}

/// Package names are `[a-z][a-z0-9-]`: nothing to encode.
fn urlencoding_name(name: &str) -> &str {
    name
}

fn template_list() -> Vec<Value> {
    TEMPLATES
        .iter()
        .map(|(name, files)| {
            let manifest: Value = files
                .iter()
                .find(|f| f.0 == "octipus-plugin.json")
                .and_then(|f| serde_json::from_str(f.1).ok())
                .unwrap_or_default();
            let contributes: Vec<&str> = ["commands", "schedules", "events", "prompt", "context"]
                .into_iter()
                .filter(|k| match manifest.get(k) {
                    Some(Value::Array(a)) => !a.is_empty(),
                    Some(_) => true,
                    None => false,
                })
                .collect();
            json!({ "name": name, "description": manifest["description"].as_str().unwrap_or_default(), "contributes": contributes })
        })
        .collect()
}

/// The resolved places `check_source` weighs a directory against.
struct Layout {
    dir: String,
    workspace: String,
    own: String,
    users: String,
    spaces: Vec<String>,
    approved: Vec<String>,
    stores: Vec<String>,
}

/// The sandbox of `workspacePackageDir`, after resolution.
fn check_source(raw: &str, l: &Layout) -> Result<String, String> {
    let dir = &l.dir;
    let approved = l.approved.iter().any(|f| is_inside(f, dir));
    let personal = is_inside(&l.own, dir) && *dir != l.own;
    let private = (is_inside(&l.users, dir) && !personal)
        || is_inside(dir, &l.users)
        || l.spaces
            .iter()
            .any(|f| is_inside(f, dir) || is_inside(dir, f));
    if private {
        return Err(format!(
            "{raw} is not a directory inside your own workspace: protected Octipus user/shared data and directories containing it cannot be plugin sources"
        ));
    }
    #[allow(clippy::nonminimal_bool)] // Node's condition, as written
    let refused = !(personal || approved) || (!approved && *dir == l.workspace) || *dir == l.own;
    if refused {
        return Err(format!(
            "{raw} is not a directory inside your own workspace ({}) or approved environment folders; choose a project folder in Settings → Environments & Access",
            l.own
        ));
    }
    if l.stores
        .iter()
        .any(|s| is_inside(s, dir) || is_inside(dir, s))
    {
        return Err(format!(
            "{raw} is in the plugin store; point at the copy you wrote in your workspace"
        ));
    }
    Ok(dir.clone())
}

impl ToolGroup for PluginDev {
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
        match name {
            "plugin_api" => block(async { Ok(self.api(self.is_admin(&ctx.user_id).await)) })?,
            "plugin_template" => {
                let want = args.get("name").map(string_of).unwrap_or_default();
                let want = octipus_models::js::trim(&want);
                if want.is_empty() {
                    return Ok(json!({ "templates": template_list() }));
                }
                let Some((_, files)) = TEMPLATES.iter().find(|t| t.0 == want) else {
                    let names: Vec<&str> = TEMPLATES.iter().map(|t| t.0).collect();
                    return Err(ToolError::NotExecuted(format!(
                        "No template \"{want}\"; the templates are {}",
                        names.join(", ")
                    )));
                };
                let mut out = template_list()
                    .into_iter()
                    .find(|t| t["name"] == want)
                    .unwrap_or_default();
                out["files"] = Value::Object(
                    files
                        .iter()
                        .map(|(p, c)| ((*p).to_owned(), json!(c)))
                        .collect(),
                );
                out["next"] = "Write every file under one new directory in your workspace (filesystem write_file), give the package its own name, implement its tools, then plugin_validate that directory.".into();
                Ok(out)
            }
            "plugin_validate" => {
                let dir = self.package_dir(args.get("path"), ctx)?;
                block(async {
                    let rt = self
                        .state
                        .plugins()
                        .await
                        .map_err(|e| failed(e.to_string()))?;
                    let v = rt
                        .svc
                        .validate_directory(Path::new(&dir))
                        .await
                        .map_err(|e| failed(e.message))?;
                    Ok(json!({
                        "path": dir, "ok": v.ok(), "name": v.name, "version": v.version,
                        "contentHash": v.content_hash, "problems": v.problems, "warnings": v.warnings,
                    }))
                })?
            }
            "plugin_install" => block(self.install(args, ctx))?,
            _ => Ok(json!({ "error": format!("Tool 'plugin_dev__{name}' not found") })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_stay_in_the_agents_workspace() {
        let base = Layout {
            dir: String::new(),
            workspace: "/d/users/u/workspaces/default/files".into(),
            own: "/d/users/u/workspaces".into(),
            users: "/d/users".into(),
            spaces: vec!["/d/spaces".into()],
            approved: vec![],
            stores: vec!["/d/plugin-packages".into()],
        };
        let with = |dir: &str| {
            check_source(
                "p",
                &Layout {
                    dir: dir.into(),
                    ..clone(&base)
                },
            )
        };
        assert!(with("/d/users/u/workspaces/default/files/plug").is_ok());
        assert!(
            with("/d/users/u/workspaces").is_err(),
            "the workspaces root itself"
        );
        assert!(
            with("/d/users/other/workspaces/default/files/x").is_err(),
            "another user"
        );
        assert!(with("/d/spaces/s/x").is_err(), "shared-space data");
        assert!(with("/d/plugin-packages/x").is_err(), "the plugin store");
        assert!(with("/etc").is_err(), "outside everything");
        assert!(with("/d/users").is_err(), "a parent of user data");
    }

    fn clone(l: &Layout) -> Layout {
        Layout {
            dir: l.dir.clone(),
            workspace: l.workspace.clone(),
            own: l.own.clone(),
            users: l.users.clone(),
            spaces: l.spaces.clone(),
            approved: l.approved.clone(),
            stores: l.stores.clone(),
        }
    }

    #[test]
    fn templates_parse() {
        assert_eq!(template_list().len(), 5);
        assert!(
            template_list()
                .iter()
                .all(|t| !t["description"].as_str().unwrap_or_default().is_empty())
        );
    }
}
