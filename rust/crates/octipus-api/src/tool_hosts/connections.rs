//! The `connections` tool group (src/tools/connections/index.ts): the
//! operator's HTTP API and Git connections used with named vault
//! credentials, which never reach the tool, the script or git's environment.
//! A thin front over the connection runtime the plugin host already uses
//! ([`credential_connections`]): `authenticated` for HTTP (bound to the
//! profile's origin, path prefix and methods, no redirect followed, every
//! credential variant masked out of the answer) and the Git broker for
//! `git_fetch`.
//! `git_push` is the same broker over `git-receive-pack`.

use std::time::Duration;

use octipus_models::js;
use octipus_tools::credential_redaction::redact_credential_data;
use octipus_tools::environment::Backend;
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};

use super::route::{Front, block, failed, schema, string_of};
use crate::routes::plugin_host::credential_connections::git::{self, Fetch, Op};
use crate::routes::plugin_host::credential_connections::{
    Authed, Caller, authenticated, available, connection_for, read_bounded, summary,
};

const ID: &str = "connections";
const REQUEST_FAILED: &str = "Authenticated connection request failed (network, TLS, cancellation or timeout); credentials withheld";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List authorized profiles and read HTTP APIs using GET",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "request",
        description: "Send an authenticated HTTP API request to an approved service",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "fetch",
        description: "Fetch Git refs into an approved local repository",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "push",
        description: "Push Git refs to an approved remote repository",
        default_level: Level::Ask,
        dangerous: true,
    },
];

pub(crate) struct Connections {
    front: Front,
    handlers: Vec<Handler>,
}

impl Connections {
    pub(crate) fn new(front: Front) -> Self {
        Self {
            front,
            handlers: handlers(),
        }
    }
}

fn handlers() -> Vec<Handler> {
    let h = |name, description, parameters, permission_action| Handler {
        name,
        description,
        parameters,
        permission_action,
    };
    let conn = json!({ "type": "string", "description": "Configured connection name" });
    let timeout = json!({ "type": "number", "description": "Execution timeout in milliseconds (1–600000)", "default": 120_000 });
    let query = json!({ "type": "object", "description": "Query string fields" });
    let git_params = |refspecs: &str| {
        schema(
            &json!({
                "connection": conn,
                "path": { "type": "string", "description": "Local repository under the connection repositoryRoots" },
                "remotePath": { "type": "string", "description": "/group/project.git on the configured origin, with exactly one leading slash. No // prefix or full URL." },
                "timeout": { "type": "number", "description": "Git timeout in milliseconds (1–1800000)", "default": 600_000 },
                "refspecs": { "type": "array", "items": { "type": "string" }, "description": refspecs },
            }),
            &["connection", "path", "remotePath", "refspecs"],
        )
    };
    vec![
        h(
            "list",
            "List connection names and approved origins/methods. Credentials are never returned. If empty, report missing connection configuration, not a missing service or invalid credential.",
            schema(&json!({}), &[]),
            "read",
        ),
        h(
            "request",
            "Authenticated HTTP API request through a configured connection. Use a relative path, method, query, headers and optional JSON/form fields. No secret values or templates. Redirects are not followed. JSON Login connections sign in and refresh internally; request the protected resource, never the login/refresh endpoint.",
            schema(
                &json!({
                    "connection": conn,
                    "path": { "type": "string", "description": "Origin-relative path; e.g. /api/json or /api/v4/projects" },
                    "timeout": timeout,
                    "method": { "type": "string", "description": "HTTP method", "enum": ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"], "default": "GET" },
                    "query": query,
                    "headers": { "type": "object", "description": "Non-authentication headers such as Accept or an API version" },
                    "json": { "type": "object", "description": "JSON request body" },
                    "form": { "type": "object", "description": "Form request fields" },
                }),
                &["connection", "path"],
            ),
            "request",
        ),
        h(
            "get",
            "Read an authenticated HTTP API through a configured connection using GET. Returns status and redacted JSON/text; no secret values or templates.",
            schema(
                &json!({
                    "connection": conn,
                    "path": { "type": "string", "description": "Origin-relative API path" },
                    "query": query,
                    "headers": { "type": "object", "description": "Non-authentication headers" },
                    "timeout": timeout,
                }),
                &["connection", "path"],
            ),
            "read",
        ),
        h(
            "git_fetch",
            "Authenticated Git fetch using a configured connection. Credentials stay in a temporary HTTP broker, never in git's environment, command line or config. Validate one repository before batching calls; fix argument errors before trying other repositories.",
            git_params(
                "Explicit refs/<source>:refs/remotes/<namespace>/... or refs/<source>:refs/tags/<namespace>/... mappings, optional leading +. Audit example: [\"+refs/heads/*:refs/remotes/pi29-audit/*\", \"+refs/tags/*:refs/tags/pi29-audit/*\"]. refs/pi29-audit/tags/* is invalid. Only explicitly requested tags are fetched; no flags.",
            ),
            "fetch",
        ),
        h(
            "git_push",
            "Authenticated Git push using a configured connection. Credentials stay in a temporary HTTP broker, never in git's environment, command line or config. Validate one repository before batching calls; fix argument errors before trying other repositories.",
            git_params("Explicit source/destination refs; no flags"),
            "push",
        ),
    ]
}

/// `String(v)` of a `Record<string,string>` argument, as header or form pairs.
fn pairs(v: Option<&Value>) -> Vec<(String, String)> {
    v.and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), string_of(v)))
        .collect()
}

/// The path with `query` set on it (`url.searchParams.set`), for an
/// origin-relative path; any other path is left for the connection's own
/// check to refuse.
fn with_query(path: &str, query: &[(String, String)]) -> String {
    if query.is_empty() || !path.starts_with('/') || path.starts_with("//") {
        return path.to_owned();
    }
    let Ok(base) = url::Url::parse("http://connection.invalid") else {
        return path.to_owned();
    };
    let Ok(mut u) = base.join(path) else {
        return path.to_owned();
    };
    let kept: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !query.iter().any(|(q, _)| q == k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    u.query_pairs_mut().clear().extend_pairs(
        kept.iter()
            .chain(query.iter())
            .map(|(k, v)| (k.as_str(), v.as_str())),
    );
    format!("{}?{}", u.path(), u.query().unwrap_or_default())
}

impl Connections {
    fn native(&self) -> Result<&crate::pipeline::Native, ToolError> {
        self.front
            .state
            .native
            .as_ref()
            .ok_or_else(|| failed("connections need a database"))
    }

    fn caller(ctx: &ToolContext) -> Caller {
        Caller {
            user: ctx.user_id.clone(),
            workspace: ctx.workspace_id.clone(),
            tool: "connections",
            agent: ctx.agent_id.clone(),
            trusted_mcp_transport: false,
        }
    }

    /// `readAvailableConnectionProfiles`: none in a space (Node `caller.space`).
    async fn profiles(
        &self,
        ctx: &ToolContext,
    ) -> Result<Vec<crate::routes::plugin_host::credential_connections::Profile>, ToolError> {
        if ctx.in_space {
            return Ok(vec![]);
        }
        available(self.native()?, &ctx.user_id, ctx.workspace_id.as_deref())
            .await
            .map_err(|e| failed(e.to_string()))
    }

    async fn request(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        get: bool,
    ) -> Result<Value, ToolError> {
        let native = self.native()?;
        if ctx.in_space {
            return Err(failed("Connection unavailable for this user/workspace."));
        }
        let name = args.get("connection").map_or_else(String::new, string_of);
        let profile = connection_for(native, &name, &ctx.user_id, ctx.workspace_id.as_deref())
            .await
            .map_err(|e| failed(e.to_string()))?;
        let (json_body, form) = if get {
            (None, None)
        } else {
            (args.get("json"), args.get("form"))
        };
        if json_body.is_some() && form.is_some() {
            return Err(failed("Supply either JSON or form fields"));
        }
        let path = with_query(
            &args.get("path").map_or_else(String::new, string_of),
            &pairs(args.get("query")),
        );
        let timeout = match args.get("timeout") {
            None | Some(Value::Null) => 120_000,
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=600_000).contains(n))
                .ok_or_else(|| failed("HTTP timeout must be 1–600000 milliseconds"))?,
        };
        let method = if get {
            "GET".to_owned()
        } else {
            args.get("method")
                .map_or_else(|| "GET".to_owned(), string_of)
        };
        let mut headers = pairs(args.get("headers"));
        let body = match (json_body, form) {
            (Some(j), _) => {
                headers.push(("Content-Type".into(), "application/json".into()));
                Some(j.to_string().into_bytes())
            }
            (_, Some(f)) => {
                headers.push((
                    "Content-Type".into(),
                    "application/x-www-form-urlencoded".into(),
                ));
                let encoded = pairs(Some(f))
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}={}",
                            js::encode_uri_component(k),
                            js::encode_uri_component(v)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("&");
                Some(encoded.into_bytes())
            }
            _ => None,
        };
        let sent = tokio::time::timeout(
            Duration::from_millis(timeout),
            authenticated(
                native,
                &profile,
                &Self::caller(ctx),
                &path,
                &method,
                headers,
                body,
            ),
        )
        .await
        .map_err(|_| failed(REQUEST_FAILED))?
        .map_err(ToolError::Failed)?;
        let Authed {
            response, secrets, ..
        } = sent;
        let status = response.status().as_u16();
        let is_json = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.contains("application/json"));
        let text = read_bounded(response, 4 * 1024 * 1024)
            .await
            .map_err(ToolError::Failed)?;
        let body = if is_json {
            serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
        } else {
            Value::String(text)
        };
        let out = json!({ "status": status, "ok": (200..300).contains(&status), "redirected": (300..400).contains(&status), "body": body });
        Ok(redact_credential_data(&out, &secrets))
    }

    async fn transfer(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
        op: Op,
    ) -> Result<Value, ToolError> {
        let native = self.native()?;
        if ctx.in_space {
            return Err(failed("Connection unavailable for this user/workspace."));
        }
        let name = args.get("connection").map_or_else(String::new, string_of);
        let profile = connection_for(native, &name, &ctx.user_id, ctx.workspace_id.as_deref())
            .await
            .map_err(|e| failed(e.to_string()))?;
        let env = ctx.environment.as_ref();
        if env.is_some_and(|e| e.backend == Backend::Ssh) {
            return Err(failed(
                "Connection Git uses a local credential broker; use the registered Git or shell tool in the selected remote environment. No local repository was accessed.",
            ));
        }
        let refspecs: Vec<String> = args
            .get("refspecs")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(string_of).collect())
            .unwrap_or_default();
        let ms = match args.get("timeout") {
            None | Some(Value::Null) => 600_000,
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=1_800_000).contains(n))
                .ok_or_else(|| failed("Git timeout must be 1–1800000 milliseconds"))?,
        };
        let host_account = ctx.account_authority && env.is_some_and(|e| e.backend == Backend::Host);
        let dirs: Vec<String> = if host_account {
            env.map(|e| e.path_directories.clone()).unwrap_or_default()
        } else {
            vec![]
        };
        let (path, remote) = (
            args.get("path").map_or_else(String::new, string_of),
            args.get("remotePath").map_or_else(String::new, string_of),
        );
        let (stdout, stderr) = git::transfer(
            native,
            &profile,
            &Self::caller(ctx),
            &Fetch {
                path: &path,
                remote_path: &remote,
                refspecs: &refspecs,
                account: ctx.account_authority,
                path_dirs: &dirs,
                timeout: Duration::from_millis(ms),
            },
            op,
        )
        .await
        .map_err(ToolError::Failed)?;
        Ok(json!({ "exitCode": 0, "stdout": stdout, "stderr": stderr }))
    }
}

impl ToolGroup for Connections {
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
            "list" => block(async {
                let list: Vec<Value> = self
                    .profiles(ctx)
                    .await?
                    .iter()
                    .filter_map(summary)
                    .collect();
                Ok(Value::Array(list))
            })?,
            "request" => block(self.request(args, ctx, false))?,
            // The scheduler bounds the whole probe, but dispatch runs this
            // handler on the blocking pool. Bound the HTTP body there as well.
            "get" if ctx.trigger == "monitor" => block(async {
                tokio::time::timeout(Duration::from_secs(30), self.request(args, ctx, true))
                    .await
                    .map_err(|_| failed(REQUEST_FAILED))?
            })?,
            "get" => block(self.request(args, ctx, true))?,
            "git_fetch" => block(self.transfer(args, ctx, Op::Fetch))?,
            "git_push" => block(self.transfer(args, ctx, Op::Push))?,
            _ => Ok(json!({ "error": format!("Tool 'connections__{name}' not found") })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_replaces_existing_keys_and_stays_relative() {
        let q = vec![
            ("a".to_owned(), "2".to_owned()),
            ("b".to_owned(), "x y".to_owned()),
        ];
        assert_eq!(with_query("/api?a=1&c=3", &q), "/api?c=3&a=2&b=x+y");
        assert_eq!(with_query("/api", &[]), "/api");
        assert_eq!(with_query("//evil.test/x", &q), "//evil.test/x");
        assert_eq!(with_query("api/x", &q), "api/x");
    }
}
