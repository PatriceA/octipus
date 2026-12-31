//! The `docker` tool group (src/tools/docker/index.ts), its Compose policy
//! (src/tools/docker/compose-policy.ts) and the argv conventions of per-user
//! Docker isolation (src/security/docker-isolation.ts), over the `docker` CLI.
//!
//! Compose has two paths, as in Node. With account authority on a host
//! environment that grants host services, Compose runs the repository's file
//! as is. Otherwise the raw YAML is vetted (no `include`/`extends`, literal
//! file and build paths, files inside the repository), `docker compose config`
//! normalises it, the result is vetted again (project-owned resources, no host
//! privileges, consented ports and bind paths) and the lifecycle command runs
//! on that captured JSON, never rereading the repository. Either path first
//! refuses a project name whose containers belong to another repository and
//! reserves the (daemon, project) identity in `docker_project_owners`.
//!
//! Deviation from Node: `docker inspect` for the isolation ownership check
//! runs with the same credential-free environment as every other docker call;
//! Node's isolation helper passes the whole process environment to it.

use std::io::{Read, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use octipus_models::js;
use serde_json::{Map, Value, json};
use sha2::Digest as _;
use sqlx::PgPool;

use crate::paths::{relative, resolve};
use crate::permissions::{Level, Permission};
use crate::workspace_fs::is_real_user_id;
use crate::{Handler, ToolContext, ToolError, ToolGroup, WorkspaceConfig, WorkspaceFs};
use crate::{parameter_schema, truthy};

const ID: &str = "docker";
const SOCKET: &str = "unix:///var/run/docker.sock";
const EXEC_TIMEOUT_MS: u64 = 30_000;
const BUILD_TIMEOUT_MS: u64 = 300_000;
const INSPECT_TIMEOUT_MS: u64 = 5000;
/// How long the `docker` client gets to act on SIGTERM before it is killed:
/// attached to a container it proxies SIGTERM so the container stops, which
/// it cannot do for SIGKILL.
const SIGKILL_GRACE: Duration = Duration::from_secs(5);
const LABEL_KEY: &str = "octipus.user_id";
const MIB: u64 = 1_048_576;

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "compose",
        description: "Manage an approved local Compose project in a named repository, including up/down, health, status and logs",
        default_level: Level::Ask,
        dangerous: true,
    },
    Permission {
        action: "list",
        description: "List Docker containers and images on the local Docker daemon",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "start",
        description: "Start stopped Docker containers on the local daemon",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "stop",
        description: "Stop running Docker containers — may interrupt active services",
        default_level: Level::Ask,
        dangerous: true,
    },
    Permission {
        action: "logs",
        description: "Read stdout/stderr logs from Docker containers",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "build",
        description: "Build Docker images from Dockerfiles in the workspace",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "exec",
        description: "Execute arbitrary commands inside running Docker containers",
        default_level: Level::Ask,
        dangerous: true,
    },
];

/// The configuration the group reads.
#[derive(Debug, Clone)]
pub struct DockerConfig {
    /// `security.dockerIsolation === 'enforce'`.
    pub isolation_enforced: bool,
    pub workspace: WorkspaceConfig,
}

pub struct Docker {
    handlers: Vec<Handler>,
    db: PgPool,
    config: DockerConfig,
}

impl Docker {
    #[must_use]
    pub fn new(db: PgPool, config: DockerConfig) -> Self {
        Self {
            handlers: handlers(),
            db,
            config,
        }
    }
}

type Param = (
    &'static str,
    &'static str,
    &'static str,
    bool,
    Option<Value>,
);

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers() -> Vec<Handler> {
    let container: Param = ("container", "string", "Container name or ID", true, None);
    let h = |name, description, params: &[Param], action| Handler {
        name,
        description,
        parameters: parameter_schema(params),
        permission_action: action,
    };
    let mut compose = h(
        "compose_project",
        "Manage an explicitly approved local host Docker Compose project, including existing stacks whose repository matches. Repository-local builds and env files are supported; use up with build:true and forceRecreate:true to rebuild/restart. Does not need a Docker socket inside the shell sandbox. Operations: status, up (waits for health), logs, down (project resources only; preserves volumes). Remote deployments still require SSH. Published host ports require approvedPorts and host bind mounts require approvedBindPaths. Host data is preserved on down. Multi-user Docker isolation currently refuses Compose; use isolated container tools.",
        &[
            (
                "operation",
                "string",
                "status, up, logs or down",
                true,
                None,
            ),
            (
                "project",
                "string",
                "Explicit Compose project name",
                true,
                None,
            ),
            (
                "cwd",
                "string",
                "Approved absolute repository directory",
                true,
                None,
            ),
            (
                "file",
                "string",
                "Compose file relative to repository (default compose.yaml)",
                false,
                None,
            ),
            (
                "build",
                "boolean",
                "Rebuild images with up (default false)",
                false,
                None,
            ),
            (
                "forceRecreate",
                "boolean",
                "Recreate containers with up (default false)",
                false,
                None,
            ),
            (
                "services",
                "array",
                "Selected service names, or omit for all services; down always covers the whole named project",
                false,
                None,
            ),
            (
                "approvedBindPaths",
                "array",
                "Explicit host paths approved for bind mounts; named volumes need no host path grant",
                false,
                None,
            ),
            (
                "approvedPorts",
                "array",
                "Explicit allowed published host port numbers",
                false,
                None,
            ),
            (
                "timeout",
                "number",
                "Total execution deadline in ms, 1000–1800000, default 600000",
                false,
                Some(json!(600_000)),
            ),
        ],
        "compose",
    );
    for (prop, items) in [
        ("services", "string"),
        ("approvedBindPaths", "string"),
        ("approvedPorts", "integer"),
    ] {
        if let Some(p) = compose.parameters["properties"][prop].as_object_mut() {
            p.insert("items".into(), json!({ "type": items }));
        }
    }
    vec![
        compose,
        h(
            "list_containers",
            "List Docker containers. Shows running containers by default, or all containers with show_all=true.",
            &[(
                "show_all",
                "boolean",
                "Show all containers including stopped (default: false)",
                false,
                None,
            )],
            "list_containers",
        ),
        h(
            "start_container",
            "Start a stopped Docker container by name or ID.",
            std::slice::from_ref(&container),
            "start_container",
        ),
        h(
            "stop_container",
            "Stop a running Docker container by name or ID.",
            &[
                container.clone(),
                (
                    "timeout",
                    "number",
                    "Timeout in seconds before force kill (default: 10)",
                    false,
                    None,
                ),
            ],
            "stop_container",
        ),
        h(
            "container_logs",
            "Get logs from a Docker container.",
            &[
                container.clone(),
                (
                    "tail",
                    "number",
                    "Number of lines from the end (default: 100)",
                    false,
                    None,
                ),
                (
                    "since",
                    "string",
                    "Show logs since timestamp or relative time (e.g., \"10m\")",
                    false,
                    None,
                ),
            ],
            "container_logs",
        ),
        h(
            "build_image",
            "Build a Docker image from a Dockerfile.",
            &[
                (
                    "path",
                    "string",
                    "Build context path (directory with Dockerfile)",
                    true,
                    None,
                ),
                (
                    "tag",
                    "string",
                    "Image tag (e.g., \"myapp:latest\")",
                    true,
                    None,
                ),
                (
                    "dockerfile",
                    "string",
                    "Dockerfile path relative to context (default: \"Dockerfile\")",
                    false,
                    None,
                ),
            ],
            "build_image",
        ),
        h(
            "exec_command",
            "Execute a command inside a running Docker container.",
            &[
                container,
                ("command", "string", "Command to execute", true, None),
            ],
            "exec_command",
        ),
    ]
}

impl ToolGroup for Docker {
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
            "compose_project" => self.compose_project(args, ctx),
            "list_containers" => self.list_containers(args, ctx),
            "start_container" => {
                let container = self.target(args, ctx)?;
                let out = run_docker(&argv(&["start", &container]), EXEC_TIMEOUT_MS, None)?;
                Ok(json!({ "container": container, "started": true, "output": out.output() }))
            }
            "stop_container" => {
                let container = self.target(args, ctx)?;
                let timeout = or_default(args.get("timeout"), "10");
                let out = run_docker(
                    &argv(&["stop", "-t", &timeout, &container]),
                    EXEC_TIMEOUT_MS,
                    None,
                )?;
                Ok(json!({ "container": container, "stopped": true, "output": out.output() }))
            }
            "container_logs" => self.container_logs(args, ctx),
            "build_image" => self.build_image(args, ctx),
            "exec_command" => {
                let container = self.target(args, ctx)?;
                let command = js_str(args.get("command"));
                let out = run_docker(
                    &argv(&["exec", &container, "sh", "-c", &command]),
                    EXEC_TIMEOUT_MS,
                    None,
                )?;
                Ok(json!({
                    "container": container,
                    "command": args.get("command"),
                    "stdout": js::trim(&out.stdout),
                    "stderr": js::trim(&out.stderr),
                }))
            }
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}

// ─── Container handlers ─────────────────────────────────────────────────────

impl Docker {
    /// `isolationActive`: a real user's call under `enforce`, unless the call
    /// runs in a host environment with host services. Any other id under
    /// `enforce` is refused rather than run unisolated.
    fn isolation_active(&self, ctx: &ToolContext) -> Result<bool, ToolError> {
        if !self.config.isolation_enforced || ctx.user_id == "system" || ctx.host_services {
            return Ok(false);
        }
        if !is_real_user_id(&ctx.user_id) {
            return Err(ToolError::Failed(format!(
                "Expected a user id (uuid), got {}",
                Value::from(ctx.user_id.as_str())
            )));
        }
        Ok(true)
    }

    /// The validated `container` of a targeted call, after the isolation
    /// ownership check (`assertOwnership`): another user's container reads as
    /// a missing one, so names cannot be enumerated by probing.
    fn target(&self, args: &Map<String, Value>, ctx: &ToolContext) -> Result<String, ToolError> {
        let container = validate_arg(args.get("container"), "container")?;
        if self.isolation_active(ctx)? {
            let label = format!("{{{{ index .Config.Labels \"{LABEL_KEY}\" }}}}");
            let owner = run_docker(
                &argv(&["inspect", "-f", &label, &container]),
                INSPECT_TIMEOUT_MS,
                None,
            );
            let mine =
                owner.is_ok_and(|o| o.exit_code == Some(0) && js::trim(&o.stdout) == ctx.user_id);
            if !mine {
                return Err(ToolError::Failed(format!(
                    "Container not found: {container}"
                )));
            }
        }
        Ok(container)
    }

    fn list_containers(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let mut a = vec!["ps".to_owned()];
        if truthy(args.get("show_all")) {
            a.push("-a".into());
        }
        if self.isolation_active(ctx)? {
            a.extend([
                "--filter".into(),
                format!("label={LABEL_KEY}={}", ctx.user_id),
            ]);
        }
        a.extend(["--format".into(), "{{json .}}".into()]);
        let out = run_docker(&a, EXEC_TIMEOUT_MS, None)?;
        let containers: Vec<Value> = js::trim(&out.stdout)
            .split('\n')
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .map(js::normalize)
            .filter(|v| truthy(Some(v)))
            .collect();
        let count = containers.len();
        Ok(json!({ "containers": containers, "count": count }))
    }

    fn container_logs(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let container = self.target(args, ctx)?;
        let mut a = argv(&["logs", "--tail", &or_default(args.get("tail"), "100")]);
        if truthy(args.get("since")) {
            a.extend(["--since".into(), validate_arg(args.get("since"), "since")?]);
        }
        a.push(container.clone());
        let out = run_docker(&a, EXEC_TIMEOUT_MS, None)?;
        let logs = js::trim(&format!("{}{}", out.stdout, out.stderr)).to_owned();
        let lines = logs.split('\n').count();
        Ok(json!({ "container": container, "logs": logs, "lineCount": lines }))
    }

    fn build_image(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let path = validate_arg(args.get("path"), "path")?;
        let tag = validate_arg(args.get("tag"), "tag")?;
        let dockerfile = if truthy(args.get("dockerfile")) {
            validate_arg(args.get("dockerfile"), "dockerfile")?
        } else {
            "Dockerfile".to_owned()
        };
        let mut a = vec!["build".to_owned()];
        if self.isolation_active(ctx)? {
            a.extend(["--label".into(), format!("{LABEL_KEY}={}", ctx.user_id)]);
        }
        a.extend([
            "-t".into(),
            tag.clone(),
            "-f".into(),
            dockerfile,
            path.clone(),
        ]);
        let out = run_docker(&a, BUILD_TIMEOUT_MS, None)?;
        let all = format!("{}{}", out.stdout, out.stderr);
        // `.slice(-5000)`: the last 5000 UTF-16 code units.
        let len = js::utf16_len(&all);
        let tail = &all[js::utf16_to_byte(&all, len.saturating_sub(5000))..];
        Ok(json!({ "tag": tag, "path": path, "output": tail }))
    }
}

/// `validateArg`: no shell metacharacters (the value is coerced to a string
/// as `RegExp.test` does).
fn validate_arg(value: Option<&Value>, label: &str) -> Result<String, ToolError> {
    let s = js_str(value);
    if s.contains([
        ';', '&', '|', '`', '$', '(', ')', '{', '}', '!', '\\', '\n', '\r',
    ]) {
        return Err(ToolError::Failed(format!(
            "Invalid {label}: contains disallowed characters"
        )));
    }
    Ok(s)
}

/// `String(value || fallback)`.
fn or_default(value: Option<&Value>, fallback: &str) -> String {
    if truthy(value) {
        js_str(value)
    } else {
        fallback.to_owned()
    }
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|&s| s.to_owned()).collect()
}

// ─── Running docker ─────────────────────────────────────────────────────────

/// One `docker` run.
#[derive(Debug)]
struct Run {
    stdout: String,
    stderr: String,
    /// `None` when a signal ended it.
    exit_code: Option<i32>,
}

impl Run {
    /// `stdout.trim() || stderr.trim()`.
    fn output(&self) -> &str {
        let out = js::trim(&self.stdout);
        if out.is_empty() {
            js::trim(&self.stderr)
        } else {
            out
        }
    }

    /// `{ stdout, stderr, exitCode }`, the head of Compose's answers.
    fn fields(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("stdout".into(), Value::from(self.stdout.as_str()));
        m.insert("stderr".into(), Value::from(self.stderr.as_str()));
        m.insert(
            "exitCode".into(),
            self.exit_code.map_or(Value::Null, Value::from),
        );
        m
    }

    fn ok(&self) -> bool {
        self.exit_code == Some(0)
    }

    fn ids(&self) -> Vec<String> {
        js::trim(&self.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }
}

/// `runDocker`: `docker <args>` with the credential-free child environment.
/// Output comes back on a non-zero exit too; a run past its deadline gets
/// SIGTERM, then SIGKILL after [`SIGKILL_GRACE`], and is an error.
fn run_docker(args: &[String], timeout_ms: u64, cwd: Option<&str>) -> Result<Run, ToolError> {
    run_child("docker", args, timeout_ms, cwd, SIGKILL_GRACE)
}

/// [`run_docker`] for any program, with the SIGKILL grace as a parameter so
/// tests can exercise escalation quickly. Escalation happens in the reaping
/// loop through the owned, still-unreaped [`Child`], so a SIGKILL can never
/// reach a recycled pid once the child has exited.
fn run_child(
    program: &str,
    args: &[String],
    timeout_ms: u64,
    cwd: Option<&str>,
    grace: Duration,
) -> Result<Run, ToolError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .envs(crate::git::child_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd.spawn().map_err(|e| {
        let code = match e.kind() {
            std::io::ErrorKind::NotFound => "ENOENT".to_owned(),
            std::io::ErrorKind::PermissionDenied => "EACCES".to_owned(),
            _ => e.to_string(),
        };
        ToolError::Failed(format!("Docker command failed: spawn {program} {code}"))
    })?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    // Pending SIGKILL time after SIGTERM went out; cleared once sent.
    let mut kill_at: Option<Instant> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return Err(ToolError::Failed(format!("Docker command failed: {e}"))),
        }
        let now = Instant::now();
        if !timed_out && now >= deadline {
            timed_out = true;
            kill_at = Some(now + sigterm(&mut child, grace));
        } else if kill_at.is_some_and(|at| now >= at) {
            // Unreaped (try_wait just said so), so the pid is still ours.
            let _ = child.kill();
            kill_at = None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if timed_out {
        return Err(ToolError::Failed(format!(
            "Docker command timed out after {timeout_ms}ms: {program} {}",
            args.first().map_or("", String::as_str)
        )));
    }
    Ok(Run {
        stdout,
        stderr,
        exit_code: status.code(),
    })
}

/// SIGTERM the unreaped child; returns the grace before SIGKILL (zero when
/// the pid is unusable and the child was killed outright).
fn sigterm(child: &mut Child, grace: Duration) -> Duration {
    let pid = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    if let Some(pid) = pid {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        grace
    } else {
        let _ = child.kill();
        Duration::ZERO
    }
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

// ─── Compose ────────────────────────────────────────────────────────────────

fn not_executed(message: impl Into<String>) -> ToolError {
    ToolError::NotExecuted(message.into())
}

/// A per-call deadline over every docker run of one Compose call.
struct Deadline {
    end: Instant,
    cwd: String,
    expired: &'static str,
}

impl Deadline {
    fn run(&self, args: &[&str], limit_ms: Option<u64>) -> Result<Run, ToolError> {
        let remaining = self.end.saturating_duration_since(Instant::now());
        let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
        if remaining_ms == 0 {
            return Err(ToolError::Failed(self.expired.to_owned()));
        }
        let mut a = argv(&["--host", SOCKET]);
        a.extend(args.iter().map(|&s| s.to_owned()));
        let timeout = limit_ms.map_or(remaining_ms, |l| l.min(remaining_ms));
        run_docker(&a, timeout, Some(&self.cwd))
    }

    /// Fail unless every container of the project was created from `cwd`.
    fn owned_by_cwd(
        &self,
        existing: &Run,
        limit: Option<u64>,
        refusal: &str,
    ) -> Result<(), ToolError> {
        for id in existing.ids() {
            let owner = self.run(
                &[
                    "inspect",
                    "-f",
                    "{{ index .Config.Labels \"com.docker.compose.project.working_dir\" }}",
                    &id,
                ],
                limit,
            )?;
            if !owner.ok() || js::trim(&owner.stdout) != self.cwd {
                return Err(not_executed(refusal));
            }
        }
        Ok(())
    }
}

/// The lifecycle command of an operation (without `--wait-timeout`).
fn operation_argv(operation: &Value, args: &Map<String, Value>) -> Vec<String> {
    match operation.as_str() {
        Some("up") => {
            let mut a = argv(&["up", "-d"]);
            if truthy(args.get("build")) {
                a.push("--build".into());
            }
            if truthy(args.get("forceRecreate")) {
                a.push("--force-recreate".into());
            }
            a.push("--wait".into());
            a
        }
        Some("down") => argv(&["down", "--remove-orphans"]),
        Some("logs") => argv(&["logs", "--tail", "200", "--no-color"]),
        _ => argv(&["ps", "--all", "--format", "json"]),
    }
}

/// The checked arguments of a Compose call.
struct ComposeCall<'a> {
    args: &'a Map<String, Value>,
    project: String,
    operation: Value,
    cwd: String,
    file: String,
    services: Vec<String>,
    ports: Vec<f64>,
    bind_paths: Vec<String>,
    timeout_ms: u64,
}

impl Docker {
    #[allow(clippy::too_many_lines)] // Node's checks, in Node's order
    fn compose_project(
        &self,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        if self.isolation_active(ctx)? {
            return Err(not_executed(
                "Compose lifecycle is unavailable under per-user Docker isolation; use isolated container operations. Host Docker may still be available.",
            ));
        }
        let operation = args.get("operation").cloned().unwrap_or(Value::Null);
        if !["status", "up", "logs", "down"].contains(&js_str(args.get("operation")).as_str()) {
            return Err(not_executed(
                "Unsupported Compose operation; use status, up, logs or down",
            ));
        }
        let project = match args.get("project") {
            Some(Value::String(p)) if valid_project(p) => p.clone(),
            _ => return Err(not_executed("Invalid Compose project name")),
        };
        let requested = match args.get("cwd") {
            Some(Value::String(c)) if c.starts_with('/') => c.clone(),
            _ => {
                return Err(not_executed(
                    "Compose requires an approved absolute repository path",
                ));
            }
        };
        // `WorkspaceFS.forAgent`: account authority opens every path.
        let fs = if ctx.account_authority {
            None
        } else {
            Some(WorkspaceFs::for_agent(&self.config.workspace, ctx).map_err(ToolError::Failed)?)
        };
        let inside = |p: &str| match &fs {
            Some(fs) => fs
                .resolve(p)
                .map_err(|_| ToolError::Failed(fs.refusal_message(p))),
            None if p.contains('\0') => Err(ToolError::Failed("path contains a null byte".into())),
            None => Ok(resolve(&[p])),
        };
        let cwd = realpath(&inside(&requested)?).map_err(PolicyError::into_failed)?;
        inside(&cwd)?;
        let named = match args.get("file") {
            Some(Value::String(f)) => f.as_str(),
            _ => "compose.yaml",
        };
        let file = realpath(&resolve(&[&cwd, named])).map_err(PolicyError::into_failed)?;
        if escapes(&relative(&cwd, &file)) {
            return Err(not_executed(
                "Compose file must be inside the approved repository",
            ));
        }
        let account = ctx.account_authority && ctx.host_services;
        let raw_text = if account {
            String::new()
        } else {
            validate_raw_compose(&file, &cwd).map_err(not_executed)?
        };
        let ports = match args.get("approvedPorts") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => {
                let ports: Vec<f64> = a.iter().filter_map(Value::as_f64).collect();
                if ports.len() != a.len()
                    || ports
                        .iter()
                        .any(|p| p.fract() != 0.0 || *p < 1.0 || *p > 65535.0)
                {
                    return Err(not_executed(
                        "approvedPorts must contain integer host ports from 1 to 65535",
                    ));
                }
                ports
            }
            Some(_) => {
                return Err(not_executed(
                    "approvedPorts must contain integer host ports from 1 to 65535",
                ));
            }
        };
        let bind_paths = string_list(args.get("approvedBindPaths"), |p| p.starts_with('/'))
            .ok_or_else(|| {
                not_executed("approvedBindPaths must contain explicit absolute host paths")
            })?;
        let timeout_ms = match args.get("timeout") {
            None | Some(Value::Null) => 600_000,
            Some(t) => t
                .as_f64()
                .filter(|t| t.fract() == 0.0 && (1000.0..=1_800_000.0).contains(t))
                .and_then(|t| format!("{t}").parse::<u64>().ok())
                .ok_or_else(|| {
                    not_executed("Compose timeout must be between 1000 and 1800000 ms")
                })?,
        };
        for flag in ["build", "forceRecreate"] {
            if args.get(flag).is_some_and(|v| !v.is_boolean()) {
                return Err(not_executed(format!("{flag} must be a boolean")));
            }
        }
        let services = string_list(args.get("services"), |name| {
            let mut b = name.bytes();
            b.next().is_some_and(|c| c.is_ascii_alphanumeric())
                && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
        })
        .ok_or_else(|| not_executed("services must contain explicit Compose service names"))?;
        if operation == "down" && !services.is_empty() {
            return Err(not_executed(
                "down operates on the whole named project; omit services",
            ));
        }
        if operation != "up" && (truthy(args.get("build")) || truthy(args.get("forceRecreate"))) {
            return Err(not_executed("build and forceRecreate apply only to up"));
        }
        let call = ComposeCall {
            args,
            project,
            operation,
            cwd,
            file,
            services,
            ports,
            bind_paths,
            timeout_ms,
        };
        if account {
            self.account_compose(&call, ctx)
        } else {
            self.snapshot_compose(&call, ctx, &raw_text)
        }
    }

    /// Explicit Docker-account authority: normal Compose, including builds,
    /// env files and existing host stacks of this repository.
    fn account_compose(
        &self,
        call: &ComposeCall<'_>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let run = Deadline {
            end: Instant::now() + Duration::from_millis(call.timeout_ms),
            cwd: call.cwd.clone(),
            expired: "Compose operation deadline exceeded; inspect its outcome before retrying",
        };
        let label = format!("label=com.docker.compose.project={}", call.project);
        let existing = run.run(
            &["ps", "-a", "--filter", &label, "--format", "{{.ID}}"],
            None,
        )?;
        if !existing.ok() {
            let mut out = existing.fields();
            out.insert("executed".into(), false.into());
            return Ok(Value::Object(out));
        }
        run.owned_by_cwd(
            &existing,
            None,
            "Compose project belongs to another repository; select that repository explicitly",
        )?;
        // Explicit lifecycle approval adopts an unregistered project, so
        // existing resources never block the claim here.
        self.claim(&call.project, &call.cwd, ctx)
            .map_err(ToolError::Failed)?;
        let mut a = argv(&[
            "compose",
            "--project-directory",
            &call.cwd,
            "-f",
            &call.file,
            "-p",
            &call.project,
        ]);
        a.extend(operation_argv(&call.operation, call.args));
        a.extend(call.services.iter().cloned());
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        let result = run.run(&refs, None)?;
        let mut out = result.fields();
        out.insert("project".into(), call.project.clone().into());
        out.insert("operation".into(), call.operation.clone());
        out.insert("executed".into(), true.into());
        out.insert("authority".into(), "account".into());
        if call.operation == "down" {
            out.insert("volumesPreserved".into(), true.into());
        }
        Ok(Value::Object(out))
    }

    /// Without account authority: vet, normalise, vet again and execute the
    /// captured configuration.
    #[allow(clippy::too_many_lines)] // one linear lifecycle, as in Node
    fn snapshot_compose(
        &self,
        call: &ComposeCall<'_>,
        ctx: &ToolContext,
        raw_text: &str,
    ) -> Result<Value, ToolError> {
        let run = Deadline {
            end: Instant::now() + Duration::from_millis(call.timeout_ms),
            cwd: call.cwd.clone(),
            expired: "Compose tool deadline expired; inspect project state before retrying",
        };
        let limit = Some(EXEC_TIMEOUT_MS);
        let failed = |e: std::io::Error| ToolError::Failed(e.to_string());
        // Removed on drop, whatever the outcome.
        let snapshot = tempfile::Builder::new()
            .prefix("octipus-compose-snapshot-")
            .tempdir_in(std::env::temp_dir())
            .map_err(failed)?;
        let dir = snapshot.path().to_string_lossy().into_owned();
        let source = format!("{dir}/source.yaml");
        write_private(&source, raw_text).map_err(failed)?;
        let env_file = compose_env_file(&call.cwd)?;
        let base = |file: &str, env: &str| {
            argv(&[
                "compose",
                "--env-file",
                env,
                "--project-directory",
                &call.cwd,
                "-f",
                file,
                "-p",
                &call.project,
            ])
        };
        let with = |head: &[String], tail: &[&str]| -> Vec<String> {
            let mut v = head.to_vec();
            v.extend(tail.iter().map(|&s| s.to_owned()));
            v
        };
        let go = |v: &[String], l: Option<u64>| {
            let r: Vec<&str> = v.iter().map(String::as_str).collect();
            run.run(&r, l)
        };
        let head = |extra: Map<String, Value>| {
            let mut m = Map::new();
            m.insert("project".into(), call.project.clone().into());
            m.insert("operation".into(), call.operation.clone());
            m.extend(extra);
            m
        };
        // Never operate on a same-named stack belonging to another repository.
        let label = format!("label=com.docker.compose.project={}", call.project);
        let ps_project = argv(&["ps", "-a", "--filter", &label, "--format", "{{.ID}}"]);
        let existing = go(&ps_project, limit)?;
        if !existing.ok() {
            let mut out = existing.fields();
            out.extend(head(Map::new()));
            out.insert("executed".into(), false.into());
            return Ok(Value::Object(out));
        }
        run.owned_by_cwd(
            &existing,
            limit,
            "Compose project name belongs to a different repository; choose a distinct approved project",
        )?;
        let volumes = go(
            &argv(&["volume", "ls", "--filter", &label, "--format", "{{.Name}}"]),
            limit,
        )?;
        let networks = go(
            &argv(&["network", "ls", "--filter", &label, "--format", "{{.Name}}"]),
            limit,
        )?;
        if !volumes.ok() || !networks.ok() {
            // `volumes.exitCode || networks.exitCode`
            let code = match volumes.exit_code {
                Some(c) if c != 0 => Some(c),
                _ => networks.exit_code,
            };
            let mut out = head(Map::new());
            out.insert("executed".into(), false.into());
            out.insert("exitCode".into(), code.map_or(Value::Null, Value::from));
            out.insert(
                "error".into(),
                "Could not verify Compose project resources".into(),
            );
            return Ok(Value::Object(out));
        }
        let parsed = go(
            &with(&base(&source, &env_file), &["config", "--format", "json"]),
            limit,
        )?;
        if !parsed.ok() {
            let mut out = head(Map::new());
            out.insert(
                "exitCode".into(),
                parsed.exit_code.map_or(Value::Null, Value::from),
            );
            out.insert("executed".into(), false.into());
            out.insert(
                "error".into(),
                "Compose configuration validation failed; inspect repository configuration without exposing credentials".into(),
            );
            return Ok(Value::Object(out));
        }
        let config = vet_config(&parsed.stdout, call).map_err(not_executed)?;
        self.claim(&call.project, &call.cwd, ctx)
            .map_err(not_executed)?;
        let snapshot_file = format!("{dir}/compose.json");
        // Compose must not interpolate the captured values a second time.
        write_private(&snapshot_file, &js::stringify(&config).replace('$', "$$"))
            .map_err(failed)?;
        let exec_base = base(&snapshot_file, "/dev/null");
        let mut command = exec_base.clone();
        command.extend(operation_argv(&call.operation, call.args));
        if call.operation == "up" {
            let wait = (call.timeout_ms / 1000).saturating_sub(5).max(1);
            command.extend(["--wait-timeout".into(), wait.to_string()]);
        }
        command.extend(call.services.iter().cloned());
        let result = go(&command, Some(call.timeout_ms))?;
        let health = if call.operation == "up" {
            Some(go(
                &with(&exec_base, &["ps", "--all", "--format", "json"]),
                limit,
            )?)
        } else {
            None
        };
        let down = call.operation == "down";
        let remaining = if down && result.ok() {
            Some(go(&ps_project, limit)?)
        } else {
            None
        };
        let mut out = result.fields();
        out.extend(head(Map::new()));
        out.insert("executed".into(), true.into());
        let health = match (&health, call.operation.as_str()) {
            (Some(h), _) => Some(h),
            (None, Some("status")) => Some(&result),
            _ => None,
        };
        if let Some(h) = health {
            out.insert("health".into(), h.stdout.clone().into());
            out.insert(
                "healthExitCode".into(),
                h.exit_code.map_or(Value::Null, Value::from),
            );
        }
        if down {
            let left = remaining.as_ref().map(Run::ids).unwrap_or_default();
            let clean = result.ok()
                && remaining
                    .as_ref()
                    .is_some_and(|r| r.ok() && js::trim(&r.stdout).is_empty());
            out.insert("cleanupSucceeded".into(), clean.into());
            out.insert("remainingContainers".into(), json!(left));
            out.insert("volumesPreserved".into(), true.into());
        }
        Ok(Value::Object(out))
    }

    /// `claimDockerProject(identity, cwd, ctx, create=true, hasResources,
    /// adopt=true)`: reserve the (daemon, project) identity for this
    /// repository and scope; registered ownership never transfers. With
    /// create and adopt both set, existing resources never refuse a claim.
    fn claim(&self, project: &str, cwd: &str, ctx: &ToolContext) -> Result<(), String> {
        let host = whoami::hostname().map_err(|e| e.to_string())?;
        let daemon = sha2::Sha256::digest(json!([host, SOCKET]).to_string().as_bytes());
        let daemon = daemon.iter().fold(String::new(), |mut h, b| {
            use std::fmt::Write as _;
            let _ = write!(h, "{b:02x}");
            h
        });
        let identity = format!("{daemon}:{project}");
        let workspace = ctx.workspace_id.clone();
        let db = self.db.clone();
        let user = ctx.user_id.clone();
        let repo = cwd.to_owned();
        tokio::runtime::Handle::try_current()
            .map_err(|e| e.to_string())?
            .block_on(async move {
                let mut tx = db.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                    .bind(format!("docker-project:{identity}"))
                    .execute(&mut *tx)
                    .await?;
                let owner: Option<(String, String, Option<String>)> = sqlx::query_as(
                    "SELECT repo_path, user_id, workspace_id FROM docker_project_owners WHERE identity = $1",
                )
                .bind(&identity)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((owner_repo, owner_user, owner_ws)) = owner {
                    if owner_repo != repo || owner_user != user || owner_ws != workspace {
                        return Ok(Err(
                            "Compose project belongs to another repository or execution scope".to_owned(),
                        ));
                    }
                    return Ok(Ok(()));
                }
                sqlx::query(
                    "INSERT INTO docker_project_owners (identity, repo_path, user_id, workspace_id) VALUES ($1, $2, $3, $4)",
                )
                .bind(&identity)
                .bind(&repo)
                .bind(&user)
                .bind(&workspace)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok::<_, sqlx::Error>(Ok(()))
            })
            .map_err(|e| e.to_string())?
    }
}

/// `^[a-z0-9][a-z0-9_-]{0,62}$`
fn valid_project(p: &str) -> bool {
    let b = p.as_bytes();
    (1..=63).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
}

/// `args[key] ?? []` as strings that each pass `ok`; `None` = refused.
fn string_list(value: Option<&Value>, ok: impl Fn(&str) -> bool) -> Option<Vec<String>> {
    match value {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().filter(|s| ok(s)).map(str::to_owned))
            .collect(),
        Some(_) => None,
    }
}

/// The repository's `.env` for interpolation, or `/dev/null` without one.
fn compose_env_file(cwd: &str) -> Result<String, ToolError> {
    let path = format!("{cwd}/.env");
    match std::fs::canonicalize(&path) {
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok("/dev/null".into()),
        Err(e) => Err(crate::filesystem::fs_error(&e, "realpath", &path, None)),
        Ok(real) => {
            let real = real.to_string_lossy().into_owned();
            if escapes(&relative(cwd, &real)) {
                return Err(not_executed(
                    "Compose .env must resolve inside the approved repository",
                ));
            }
            let meta = std::fs::metadata(&real)
                .map_err(|e| crate::filesystem::fs_error(&e, "stat", &real, None))?;
            if !meta.is_file() {
                return Err(not_executed("Compose .env must be a regular file"));
            }
            Ok(real)
        }
    }
}

fn write_private(path: &str, text: &str) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())
}

/// Parse `docker compose config` output, canonicalise bind sources and vet
/// the result; the configuration to execute.
fn vet_config(stdout: &str, call: &ComposeCall<'_>) -> Result<Value, String> {
    let mut config = serde_json::from_str::<Value>(stdout)
        .map(js::normalize)
        .map_err(|_| "Invalid Compose configuration JSON".to_owned())?;
    let approved =
        resolve_compose_bind_paths(&mut config, &call.bind_paths).map_err(|e| e.message)?;
    validate_compose_config(&config, &call.ports, &approved)?;
    validate_compose_filesystem(&config, &call.cwd).map_err(|e| e.message)?;
    Ok(config)
}

// ─── Compose policy (compose-policy.ts) ─────────────────────────────────────
//
// ponytail: JavaScript property access is modelled for objects, arrays and
// strings (what YAML and `docker compose config` produce); a `null` entry
// where Node reads a property answers Node's TypeError only for services and
// build sections, the shapes a repository file can plausibly hold.

/// A policy failure: Node's message, and whether it was `ENOENT`.
#[derive(Debug)]
struct PolicyError {
    message: String,
    enoent: bool,
}

impl PolicyError {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            enoent: false,
        }
    }

    #[allow(clippy::needless_pass_by_value)] // used as a `map_err` function
    fn into_failed(self) -> ToolError {
        ToolError::Failed(self.message)
    }
}

impl From<PolicyError> for String {
    fn from(e: PolicyError) -> Self {
        e.message
    }
}

const OUTSIDE_REPO: &str = "Compose host files must resolve inside the approved repository";

/// `rel.startsWith('..') || isAbsolute(rel)`
fn escapes(rel: &str) -> bool {
    rel.starts_with("..") || rel.starts_with('/')
}

/// `fs.promises.realpath`.
fn realpath(path: &str) -> Result<String, PolicyError> {
    std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| PolicyError {
            message: crate::filesystem::fs_error(&e, "realpath", path, None)
                .message()
                .to_owned(),
            enoent: e.raw_os_error() == Some(libc::ENOENT),
        })
}

/// JavaScript `String(value)` (`undefined` for a missing one).
fn js_str(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(v @ Value::Number(_)) => js::stringify(v),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                if v.is_null() {
                    String::new()
                } else {
                    js_str(Some(v))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// `value.key` (`undefined` unless `value` is an object).
fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|o| o.get(key))
}

/// `Object.values(value ?? {})`.
fn values(value: Option<&Value>) -> Vec<&Value> {
    match value {
        Some(Value::Object(o)) => o.values().collect(),
        Some(Value::Array(a)) => a.iter().collect(),
        _ => Vec::new(),
    }
}

/// `for (const x of value ?? [])` over arrays (strings yield characters,
/// which carry none of the properties read).
fn items(value: Option<&Value>) -> &[Value] {
    match value {
        Some(Value::Array(a)) => a,
        _ => &[],
    }
}

/// Node's `TypeError` for reading `key` of a `null` entry.
fn null_read(value: &Value, key: &str) -> Result<(), String> {
    if value.is_null() {
        Err(format!("Cannot read properties of null (reading '{key}')"))
    } else {
        Ok(())
    }
}

/// `validateComposeConfig`: Compose is executable repository configuration,
/// approved as a whole project.
fn validate_compose_config(
    config: &Value,
    approved_ports: &[f64],
    approved_binds: &[String],
) -> Result<(), String> {
    let approved_bind = |source: &str| {
        approved_binds.iter().any(|root| {
            let rel = relative(root, source);
            rel.is_empty() || !escapes(&rel)
        })
    };
    let prefix = format!("{}_", js_str(get(config, "name")));
    for kind in ["volumes", "networks", "secrets", "configs"] {
        for resource in values(get(config, kind)) {
            null_read(resource, "external")?;
            let g = |k| get(resource, k);
            let driver = g("driver");
            let custom_driver = truthy(driver)
                && driver.and_then(Value::as_str) != Some("local")
                && driver.and_then(Value::as_str) != Some("bridge");
            let foreign_name = truthy(g("name")) && !js_str(g("name")).starts_with(&prefix);
            if truthy(g("external")) || truthy(g("driver_opts")) || custom_driver || foreign_name {
                return Err(format!(
                    "Compose {kind} must be project-owned; external or custom resources are unsupported"
                ));
            }
            if truthy(g("file")) || truthy(g("environment")) {
                return Err("Compose secret/config files and host environment sources are unsupported; use image-contained configuration".into());
            }
        }
    }
    for service in values(get(config, "services")) {
        let g = |k| get(service, k);
        let devices = g("deploy")
            .and_then(|d| get(d, "resources"))
            .and_then(|r| get(r, "reservations"))
            .and_then(|r| get(r, "devices"));
        let privileged = [
            "runtime",
            "gpus",
            "device_cgroup_rules",
            "userns_mode",
            "cgroup",
            "cgroup_parent",
            "security_opt",
            "privileged",
            "network_mode",
            "pid",
            "ipc",
            "devices",
            "cap_add",
            "volumes_from",
            "container_name",
            "use_api_socket",
            "develop",
            "provider",
            "post_start",
            "pre_stop",
        ];
        if truthy(devices) || privileged.iter().any(|k| truthy(g(k))) {
            return Err("Compose host privileges, shared namespaces and custom container names are unsupported".into());
        }
        for volume in items(g("volumes")) {
            if get(volume, "type").and_then(Value::as_str) == Some("bind") {
                let source = get(volume, "source");
                if !truthy(source) || !approved_bind(&js_str(source)) {
                    return Err("Compose bind source requires an explicitly approved host path in approvedBindPaths".into());
                }
            }
        }
        if let Some(build) = g("build").filter(|b| b.is_object())
            && build_needs_runtime(build)
        {
            return Err("Compose build host privileges, SSH forwarding, secrets and additional contexts require a separately configured build runtime".into());
        }
        for port in items(g("ports")) {
            let published = get(port, "published");
            let text = js_str(published);
            let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
            let number = text.parse::<f64>().unwrap_or(f64::NAN);
            #[allow(clippy::float_cmp)] // `Array.includes` compares exactly
            let consented = digits && approved_ports.contains(&number);
            if !consented {
                let shown = match published {
                    None | Some(Value::Null) => "(dynamic)".to_owned(),
                    v => js_str(v),
                };
                return Err(format!(
                    "Compose published port {shown} requires explicit approvedPorts consent"
                ));
            }
        }
    }
    Ok(())
}

fn build_needs_runtime(build: &Value) -> bool {
    let g = |k| get(build, k);
    truthy(g("privileged"))
        || g("network").and_then(Value::as_str) == Some("host")
        || ["entitlements", "ssh", "secrets", "additional_contexts"]
            .iter()
            .any(|k| truthy(g(k)))
}

/// `validateComposeFilesystem`: every host file Compose would read resolves
/// inside the repository (lexical containment is insufficient for symlinks).
fn validate_compose_filesystem(config: &Value, repo: &str) -> Result<(), PolicyError> {
    let check = |path: &str| -> Result<(), PolicyError> {
        let requested = resolve(&[repo, path]);
        if escapes(&relative(repo, &requested)) {
            return Err(PolicyError::plain(OUTSIDE_REPO));
        }
        let actual = realpath(&requested)?;
        if escapes(&relative(repo, &actual)) {
            return Err(PolicyError::plain(OUTSIDE_REPO));
        }
        Ok(())
    };
    for kind in ["secrets", "configs"] {
        for resource in values(get(config, kind)) {
            if let Some(file) = get(resource, "file").filter(|f| truthy(Some(f))) {
                check(&js_str(Some(file)))?;
            }
        }
    }
    for service in values(get(config, "services")) {
        null_read(service, "volumes").map_err(PolicyError::plain)?;
        for volume in items(get(service, "volumes")) {
            if get(volume, "type").and_then(Value::as_str) == Some("bind")
                && let Some(source) = get(volume, "source").filter(|s| truthy(Some(s)))
            {
                realpath(&js_str(Some(source)))?;
            }
        }
        let env_files: Vec<&Value> = match get(service, "env_file") {
            Some(Value::Array(a)) => a.iter().collect(),
            Some(f) if truthy(Some(f)) => vec![f],
            _ => Vec::new(),
        };
        for file in env_files {
            let path = match file {
                Value::String(s) => s.clone(),
                other => js_str(get(other, "path")),
            };
            if let Err(error) = check(&path) {
                let optional =
                    !file.is_string() && get(file, "required") == Some(&Value::Bool(false));
                if !(optional && error.enoent) {
                    return Err(error);
                }
                let parent = realpath(&resolve(&[repo, &path, ".."]))?;
                if escapes(&relative(repo, &parent)) {
                    return Err(PolicyError::plain(OUTSIDE_REPO));
                }
            }
        }
        if let Some(build) = get(service, "build").filter(|b| truthy(Some(b))) {
            let (context, dockerfile) = match build {
                Value::String(s) => (s.clone(), Some("Dockerfile".to_owned())),
                b => {
                    let context = match get(b, "context") {
                        None | Some(Value::Null) => ".".to_owned(),
                        c => js_str(c),
                    };
                    let dockerfile = (!truthy(get(b, "dockerfile_inline"))).then(|| {
                        match get(b, "dockerfile") {
                            None | Some(Value::Null) => "Dockerfile".to_owned(),
                            d => js_str(d),
                        }
                    });
                    (context, dockerfile)
                }
            };
            check(&context)?;
            if let Some(dockerfile) = dockerfile {
                check(&resolve(&[repo, &context, &dockerfile]))?;
            }
        }
    }
    Ok(())
}

/// `validateRawCompose`: reject imports before Compose can read outside files
/// or erase their provenance; the file's text.
fn validate_raw_compose(file: &str, repo: &str) -> Result<String, String> {
    let fs_err = |e: &std::io::Error, syscall| {
        crate::filesystem::fs_error(e, syscall, file, None)
            .message()
            .to_owned()
    };
    let meta = std::fs::symlink_metadata(file).map_err(|e| fs_err(&e, "lstat"))?;
    let too_big = || "Compose configuration exceeds 1 MiB".to_owned();
    if meta.len() > MIB {
        return Err(too_big());
    }
    let bytes = std::fs::read(file).map_err(|e| fs_err(&e, "open"))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if text.len() as u64 > MIB {
        return Err(too_big());
    }
    let raw = load_yaml(&text)
        .ok_or("Invalid Compose YAML; parser excerpts are omitted to protect credential values")?;
    if !(raw.is_object() || raw.is_array()) || truthy(get(&raw, "include")) {
        return Err(
            "Compose include is unsupported; keep configuration in the approved repository".into(),
        );
    }
    let services = values(get(&raw, "services"));
    for service in &services {
        null_read(service, "extends")?;
        if truthy(get(service, "extends")) {
            return Err(
                "Compose extends is unsupported; keep configuration in the approved repository"
                    .into(),
            );
        }
    }
    // Inspect file sources before Compose reads env files or flattens build
    // provenance.
    for service in &services {
        let build = get(service, "build");
        if build == Some(&Value::Null) {
            // `typeof null === 'object'`: Node reads `build.dockerfile`.
            return Err("Cannot read properties of null (reading 'dockerfile')".into());
        }
        let sources = [
            get(service, "env_file"),
            match build {
                Some(Value::String(_)) => build,
                Some(b) => get(b, "context"),
                None => None,
            },
            build
                .filter(|b| !b.is_string())
                .and_then(|b| get(b, "dockerfile")),
        ];
        if sources
            .iter()
            .flatten()
            .any(|v| v.to_string().contains('$'))
        {
            return Err("Compose file and build paths must be literal repository paths; environment interpolation in these paths is unsupported".into());
        }
        if let Some(b) = build.filter(|b| b.is_object())
            && build_needs_runtime(b)
        {
            return Err("Compose build requires a separately configured runtime for host privileges or external sources".into());
        }
    }
    for kind in ["secrets", "configs"] {
        for resource in values(get(&raw, kind)) {
            null_read(resource, "file")?;
            if truthy(get(resource, "file")) || truthy(get(resource, "environment")) {
                return Err("Compose host secret/config sources are unsupported".into());
            }
        }
    }
    validate_compose_filesystem(&raw, repo)?;
    Ok(text)
}

/// `resolveComposeBindPaths`: canonicalise the consented host paths and every
/// bind source before snapshot execution.
fn resolve_compose_bind_paths(
    config: &mut Value,
    approved: &[String],
) -> Result<Vec<String>, PolicyError> {
    let approved = approved
        .iter()
        .map(|p| realpath(p))
        .collect::<Result<Vec<_>, _>>()?;
    if config.is_null() {
        return Err(PolicyError::plain(
            "Cannot read properties of null (reading 'services')",
        ));
    }
    if let Some(services) = config.get_mut("services").and_then(Value::as_object_mut) {
        for service in services.values_mut() {
            null_read(service, "volumes").map_err(PolicyError::plain)?;
            let Some(volumes) = service.get_mut("volumes").and_then(Value::as_array_mut) else {
                continue;
            };
            for volume in volumes {
                let bind = volume.get("type").and_then(Value::as_str) == Some("bind");
                if let (true, Some(source)) = (bind, volume.get_mut("source"))
                    && truthy(Some(source))
                {
                    *source = Value::from(realpath(&js_str(Some(source)))?);
                }
            }
        }
    }
    Ok(approved)
}

/// js-yaml 5 `load`: `None` for invalid YAML, an empty stream (only blanks
/// or comments), several documents or one that is too deep or large, else the
/// document as JSON (merge keys applied).
pub(crate) fn load_yaml(text: &str) -> Option<Value> {
    if !crate::yaml::fits(text) {
        return None;
    }
    let docs = yaml_rust2::YamlLoader::load_from_str(text).ok()?;
    match docs.as_slice() {
        [doc] => Some(yaml_to_json(doc)),
        _ => None,
    }
}

fn yaml_to_json(y: &yaml_rust2::Yaml) -> Value {
    use yaml_rust2::Yaml;
    match y {
        Yaml::Real(s) => s.parse::<f64>().ok().map_or(Value::Null, js::number),
        Yaml::Integer(i) => Value::from(*i),
        Yaml::String(s) => Value::from(s.as_str()),
        Yaml::Boolean(b) => Value::Bool(*b),
        Yaml::Array(a) => Value::Array(a.iter().map(yaml_to_json).collect()),
        Yaml::Hash(h) => {
            let mut out = Map::new();
            let mut merged = Vec::new();
            for (k, v) in h {
                if k.as_str() == Some("<<") {
                    match v {
                        Yaml::Array(list) => merged.extend(list.iter().map(yaml_to_json)),
                        other => merged.push(yaml_to_json(other)),
                    }
                    continue;
                }
                out.insert(yaml_key(k), yaml_to_json(v));
            }
            // Explicit keys win; among merged maps the earlier one does.
            for m in merged {
                if let Value::Object(m) = m {
                    for (k, v) in m {
                        out.entry(k).or_insert(v);
                    }
                }
            }
            Value::Object(out)
        }
        Yaml::Alias(_) | Yaml::Null | Yaml::BadValue => Value::Null,
    }
}

fn yaml_key(k: &yaml_rust2::Yaml) -> String {
    match k {
        yaml_rust2::Yaml::String(s) | yaml_rust2::Yaml::Real(s) => s.clone(),
        other => js_str(Some(&yaml_to_json(other))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_number_keeps_its_digits() {
        let v = json!([9_007_199_254_740_993_i64, 1.0]);
        assert_eq!(js_str(Some(&v)), "9007199254740993,1");
    }

    fn sh(script: &str) -> Vec<String> {
        vec!["-c".into(), script.into()]
    }

    #[test]
    fn timeout_sigterm_ends_child_without_waiting_for_grace() {
        let start = Instant::now();
        let err = run_child(
            "/bin/sh",
            &sh("exec sleep 30"),
            100,
            None,
            Duration::from_secs(10),
        )
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
        assert!(err.contains("timed out after 100ms"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn timeout_escalates_to_sigkill_when_sigterm_is_ignored() {
        let start = Instant::now();
        let script = "trap '' TERM; while :; do sleep 0.05; done";
        let err = run_child(
            "/bin/sh",
            &sh(script),
            100,
            None,
            Duration::from_millis(300),
        )
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
        assert!(err.contains("timed out after 100ms"), "{err}");
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(400), "{took:?}");
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    #[test]
    fn prompt_exit_is_not_a_timeout() {
        let run = run_child("/bin/sh", &sh("echo hi; exit 3"), 5000, None, SIGKILL_GRACE)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((run.stdout.as_str(), run.exit_code), ("hi\n", Some(3)));
    }

    #[test]
    fn yaml_merge_keys_apply_and_explicit_keys_win() {
        let v = load_yaml("b: &b {x: 1, y: 2}\ns:\n  <<: *b\n  y: 3\n").unwrap();
        assert_eq!(v["s"], json!({ "y": 3, "x": 1 }));
        assert!(
            load_yaml("a: 1\na: 2\n").is_none(),
            "duplicate keys are invalid"
        );
        assert!(
            load_yaml("a: 1\n---\nb: 2\n").is_none(),
            "one document only"
        );
        assert!(load_yaml("").is_none() && load_yaml("# c\n").is_none());
        assert_eq!(load_yaml("---\n"), Some(Value::Null));
    }

    #[test]
    fn project_names_and_arguments() {
        assert!(valid_project("a"));
        assert!(valid_project(&format!("a{}", "b".repeat(62))));
        assert!(!valid_project(&format!("a{}", "b".repeat(63))));
        assert!(!valid_project("-a") && !valid_project("A") && !valid_project(""));
        assert!(validate_arg(Some(&json!("a;b")), "x").is_err());
        assert_eq!(validate_arg(Some(&json!(5)), "x").unwrap(), "5");
        assert_eq!(or_default(Some(&json!(0)), "10"), "10");
        assert_eq!(js_str(Some(&json!([1, null, "a"]))), "1,,a");
    }

    #[test]
    fn merge_sequences_preserve_first_map_and_explicit_safe_override() {
        let v = load_yaml(
            "a: &a {privileged: true, image: first}\nb: &b {privileged: false, image: second}\nservices:\n  web:\n    <<: [*a, *b]\n    privileged: false\n",
        )
        .unwrap();
        assert_eq!(
            v["services"]["web"],
            json!({ "image": "first", "privileged": false })
        );
        assert!(validate_compose_config(&v, &[], &[]).is_ok());
    }

    #[test]
    fn approved_binds_require_directory_boundary_and_ports_require_exact_consent() {
        let config = |source: &str, published: Value| {
            json!({
                "name": "test",
                "services": { "web": {
                    "volumes": [{ "type": "bind", "source": source }],
                    "ports": [{ "published": published }],
                } },
            })
        };
        let roots = ["/approved/data".into()];
        for source in ["/approved/data", "/approved/data/child"] {
            for port in [json!(1), json!("65535")] {
                assert!(
                    validate_compose_config(&config(source, port), &[1.0, 65535.0], &roots).is_ok()
                );
            }
        }
        for source in ["/approved/database", "/approved/data/../outside"] {
            assert!(validate_compose_config(&config(source, json!(1)), &[1.0], &roots).is_err());
        }
        assert!(
            validate_compose_config(&config("/approved/data", json!(2)), &[1.0], &roots).is_err()
        );
        // JavaScript truthiness: false privilege flags permit ordinary services.
        assert!(
            validate_compose_config(
                &json!({ "services": { "web": {
            "privileged": false, "network_mode": "", "gpus": null
        } } }),
                &[],
                &[]
            )
            .is_ok()
        );
    }
}
