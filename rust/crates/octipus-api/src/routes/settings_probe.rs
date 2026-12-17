//! The two runtime probes of the host-bound settings routes:
//! `checkEnvironmentReadiness` (src/security/environment-readiness.ts) for
//! `POST /execution-environments/:id/test`, and the write probe of
//! `POST /companion-maintenance/test` (src/api/routes/settings.ts with
//! `maintenanceRuntime`, src/core/companion/maintenance.ts).
//!
//! Both run through the shell's runtime ([`octipus_tools::environment`]):
//! this host, bubblewrap for a sandbox environment, or the `ssh` transport.
//! Node probes with its own binary (`process.execPath -e …`, `node` over
//! SSH); a backend without Node probes with `sh` instead. The answers are
//! the same texts; the deviation is the program that must exist in the
//! runtime (`sh` rather than `node`), recorded in docs/handoffs/d9d25684.md.

use octipus_models::js;
use octipus_tools::ToolError;
use octipus_tools::environment::{
    Backend, EnvironmentCredential, ExecutionEnvironment, HOST_IDENTITY_ENV, Secret, SshTarget,
    environment_shell_options, environment_tool_home, exec_in_environment, quote_runtime_arg,
    with_tool_home,
};
use octipus_tools::shell::exec::{self, ExecOptions, ShellExecResult};
use octipus_tools::shell::sandbox::{CliRuntime, SandboxMode, approved_cli_runtimes};
use regex::Regex;
use serde_json::{Value, json};

use crate::pipeline::Failure;
use crate::routes::settings::Ctx;
use crate::routes::vault;

/// `security.shellSandbox`, `security.shellSshAgent` and the approved CLI
/// runtimes: what `LocalShellOperations` reads from the configuration.
pub(super) struct HostShell {
    pub sandbox_mode: SandboxMode,
    pub ssh_agent: bool,
    pub cli_runtimes: Vec<CliRuntime>,
}

impl HostShell {
    pub(super) async fn read(c: &Ctx<'_>) -> Result<Self, Failure> {
        let configured: Vec<CliRuntime> = c
            .get("security.cliRuntimes")
            .await?
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some(CliRuntime {
                    name: e.get("name")?.as_str()?.to_owned(),
                    path: e.get("path")?.as_str()?.to_owned(),
                    resolved_path: e.get("resolvedPath")?.as_str()?.to_owned(),
                })
            })
            .collect();
        Ok(Self {
            sandbox_mode: SandboxMode::from_setting(c.get("security.shellSandbox").await?.as_str()),
            ssh_agent: c.get("security.shellSshAgent").await? == Value::Bool(true),
            cli_runtimes: approved_cli_runtimes(&configured),
        })
    }
}

fn check(name: &str, passed: bool, detail: impl Into<String>) -> Value {
    json!({ "name": name, "passed": passed, "detail": detail.into() })
}

fn error_text(e: &ToolError) -> String {
    match e {
        ToolError::NotExecuted(m) | ToolError::Failed(m) => m.clone(),
    }
}

fn ok(r: &ShellExecResult) -> bool {
    r.exit_code == Some(0) && !r.killed
}

/// `s.slice(0, 8000)` in UTF-16 units.
fn head(s: &str) -> &str {
    &s[..js::utf16_to_byte(s, 8000)]
}

/// The saved profile as the runtime reads it, its vault bindings decrypted
/// in order (`environmentCredentialOptions`); `Err` names the first binding
/// that is unavailable.
async fn runtime_profile(
    c: &Ctx<'_>,
    profile: &Value,
) -> Result<Result<ExecutionEnvironment, String>, Failure> {
    let agent = format!(
        "readiness-{}",
        profile
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    );
    let environment = runtime_environment(c.db, c.native, profile, &agent, true).await?;
    Ok(
        match environment.credentials.iter().find(|b| b.value.is_none()) {
            Some(b) => Err(format!(
                "Credential {} is unavailable, expired or not permitted for execution environments. Connect it in Secrets and test readiness again.",
                b.secret
            )),
            None => Ok(environment),
        },
    )
}

/// A parsed `security.executionEnvironments` entry as a tool's run reads
/// it. With `credentials`, its vault bindings are decrypted in order for
/// `agent` (`getByNameAuthorized`, tool `execution-environment`) up to the
/// first one that is unavailable, which stays `None` with every later one
/// (a run refuses at that binding, as Node's loop throws there). Without,
/// every binding is `None` (the call runs no command).
///
/// # Errors
/// The vault cannot be opened or read.
pub(crate) async fn runtime_environment(
    db: &sqlx::PgPool,
    native: &crate::pipeline::Native,
    profile: &Value,
    agent: &str,
    credentials: bool,
) -> Result<ExecutionEnvironment, Failure> {
    let s = |k: &str| profile.get(k).and_then(Value::as_str).unwrap_or_default();
    let b = |k: &str| profile.get(k).and_then(Value::as_bool).unwrap_or_default();
    let list = |k: &str| -> Vec<String> {
        profile
            .get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let user = s("userId");
    let workspace = profile.get("workspaceId").and_then(Value::as_str);
    let mut bindings: Vec<EnvironmentCredential> = profile
        .get("credentials")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|b| {
            let f = |k: &str| {
                b.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            EnvironmentCredential {
                variable: f("variable"),
                secret: f("secret"),
                value: None,
            }
        })
        .collect();
    if credentials && !bindings.is_empty() {
        let keys = native.vault_keys().await?;
        for binding in &mut bindings {
            let value = vault::get_by_name_authorized(
                db,
                &keys,
                user,
                workspace,
                &binding.secret,
                "execution-environment",
                vault::AgentAccess::Agent(agent),
            )
            .await?
            .filter(|v| !v.is_empty());
            let Some(value) = value else { break };
            binding.value = Some(Secret(value));
        }
    }
    let ssh = profile.get("ssh").and_then(|t| {
        Some(SshTarget {
            host: t.get("host")?.as_str()?.to_owned(),
            user: t.get("user")?.as_str()?.to_owned(),
            port: t
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(22),
        })
    });
    Ok(ExecutionEnvironment {
        id: s("id").to_owned(),
        user_id: user.to_owned(),
        backend: match s("backend") {
            "sandbox" => Backend::Sandbox,
            "ssh" => Backend::Ssh,
            _ => Backend::Host,
        },
        host_identity: b("hostIdentity"),
        roots: list("roots"),
        path_directories: list("pathDirectories"),
        credentials: bindings,
        network: b("network"),
        host_services: b("hostServices"),
        all_installed_programs: s("installedPrograms") == "all",
        ssh,
    })
}

/// The probe programs, `sh` where Node runs `node -e`.
const LAUNCH: &str = "sh -c 'exit 0'";

fn write_probe(name: &str, ok: &str) -> String {
    format!(
        "sh -c {}",
        quote_runtime_arg(&format!(
            "set -C; umask 077; p={name}; printf probe > \"$p\" && rm -f -- \"$p\" && printf {ok}"
        ))
    )
}

/// `ENVIRONMENT_INVENTORY_PROGRAM`'s data: each executable file on PATH as
/// two lines (directory, name), an empty line, then `~/.ssh/config` (shell
/// builtins only, so a PATH without `cat` still works). The
/// backend sorts, deduplicates and parses ([`inventory`]).
const INVENTORY: &str = "set -f; IFS=:; for d in $PATH; do [ -n \"$d\" ] || continue; set +f; for f in \"$d\"/* \"$d\"/.[!.]* \"$d\"/..?*; do n=${f##*/}; case $n in *'\n'*) continue;; esac; [ -f \"$f\" ] && [ -x \"$f\" ] && printf '%s\\n%s\\n' \"$d\" \"$n\"; done; set -f; done; printf '\\n'; { while IFS= read -r l || [ -n \"$l\" ]; do printf '%s\\n' \"$l\"; done < \"$HOME/.ssh/config\"; } 2>/dev/null; exit 0";

static SSH_HOST_LINE: std::sync::LazyLock<Option<Regex>> =
    std::sync::LazyLock::new(|| Regex::new(r"(?i)^\s*Host\s+(.+?)\s*(?:#.*)?$").ok());
static SSH_ALIAS: std::sync::LazyLock<Option<Regex>> =
    std::sync::LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*$").ok());

/// JavaScript's default `sort`: UTF-16 code units.
fn js_sort(v: &mut [String]) {
    v.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
}

/// `{ commands, sshAliases, truncated }` from [`INVENTORY`]'s output, as the
/// Node program builds it: directories in PATH order, names sorted within
/// one, the first of a name kept, at most 4096.
fn inventory(out: &str) -> Value {
    const MAX: usize = 4096;
    let mut lines = out.split('\n');
    let mut dirs: Vec<(String, Vec<String>)> = vec![];
    while let Some(dir) = lines.next().filter(|d| !d.is_empty()) {
        let Some(name) = lines.next() else { break };
        match dirs.last_mut() {
            Some((d, names)) if d == dir => names.push(name.to_owned()),
            _ => dirs.push((dir.to_owned(), vec![name.to_owned()])),
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut commands = vec![];
    for (dir, mut names) in dirs {
        js_sort(&mut names);
        for name in names {
            if commands.len() >= MAX {
                break;
            }
            if seen.insert(name.clone()) {
                let path = format!("{}/{name}", dir.trim_end_matches('/'));
                commands.push(json!({ "name": name, "path": path }));
            }
        }
    }
    let mut aliases: Vec<String> = vec![];
    let config: Vec<&str> = lines.collect();
    for line in config.join("\n").split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(m) = SSH_HOST_LINE.as_ref().and_then(|r| r.captures(line)) else {
            continue;
        };
        for name in m[1].split_whitespace() {
            if SSH_ALIAS.as_ref().is_some_and(|r| r.is_match(name))
                && !aliases.iter().any(|a| a == name)
            {
                aliases.push(name.to_owned());
            }
        }
    }
    js_sort(&mut aliases);
    let truncated = commands.len() >= MAX;
    json!({ "commands": commands, "sshAliases": aliases, "truncated": truncated })
}

/// `checkEnvironmentReadiness(profile, command)`.
pub(super) async fn readiness(
    c: &Ctx<'_>,
    profile: &Value,
    command: Option<String>,
) -> Result<Value, Failure> {
    let unreachable = |summary: String, checks: &[Value]| json!({ "status": "unreachable", "summary": summary, "checks": checks });
    let environment = match runtime_profile(c, profile).await? {
        Ok(e) => e,
        Err(why) => return Ok(unreachable(why, &[])),
    };
    let host = HostShell::read(c).await?;
    let account = profile.get("authority").and_then(Value::as_str) == Some("account");
    let scan = account || profile.get("installedPrograms").and_then(Value::as_str) == Some("all");
    let run = tokio::task::spawn_blocking(move || {
        probe(&environment, &host, account, scan, command.as_deref())
    })
    .await
    .map_err(|e| Failure::internal(e.to_string()))?;
    Ok(run.unwrap_or_else(|(why, checks)| unreachable(why, &checks)))
}

/// The probes of [`readiness`], in Node's order; `Err` is the outer catch.
#[allow(clippy::too_many_lines)] // one Node function, kept in its order
fn probe(
    environment: &ExecutionEnvironment,
    host: &HostShell,
    account: bool,
    scan: bool,
    command: Option<&str>,
) -> Result<Value, (String, Vec<Value>)> {
    let mut checks = vec![];
    let home = environment_tool_home(environment).map_err(|e| (error_text(&e), vec![]))?;
    let mut options = ExecOptions {
        timeout: Some(std::time::Duration::from_secs(15)),
        ssh_agent_enabled: host.ssh_agent,
        cli_runtimes: host.cli_runtimes.clone(),
        ..environment_shell_options(environment)
    };
    if let Some(home) = &home {
        options.env = with_tool_home(options.env, home);
        options.unset_env = HOST_IDENTITY_ENV.iter().map(|v| (*v).to_owned()).collect();
        options
            .extra_read_write
            .push(home.dir.to_string_lossy().into_owned());
    }
    checks.push(check(
        "Connected credentials",
        true,
        if environment.credentials.is_empty() {
            "No encrypted credential bindings configured."
        } else {
            "All configured credentials are available to this runtime."
        },
    ));
    let root = environment.roots.first().cloned().unwrap_or_default();
    let ssh = environment.backend == Backend::Ssh;
    let run = |command: &str| {
        exec_in_environment(
            environment,
            "shell",
            command,
            &root,
            options.clone(),
            account,
        )
    };
    let launched = run(LAUNCH).map_err(|e| (error_text(&e), checks.clone()))?;
    let detail = if launched.exit_code == Some(0) {
        match &environment.ssh {
            Some(t) if ssh => format!("{}@{}", t.user, t.host),
            _ => format!(
                "{}@{}",
                whoami::username().unwrap_or_default(),
                whoami::hostname().unwrap_or_default()
            ),
        }
    } else {
        "Runtime did not launch. Check executable, sandbox runner, SSH trust and account access."
            .to_owned()
    };
    checks.push(check("Execution", ok(&launched), detail.clone()));
    if !ok(&launched) {
        return Ok(json!({
            "status": if ssh { "not_connected" } else { "not_installed" },
            "summary": detail,
            "checks": checks,
        }));
    }
    let name = format!(".octipus-probe-{}", uuid::Uuid::new_v4());
    let write =
        run(&write_probe(&name, "write-ok")).map_err(|e| (error_text(&e), checks.clone()))?;
    let writable = ok(&write) && write.stdout == "write-ok";
    checks.push(check(
        "Project files",
        writable,
        if writable {
            "The runtime can write to its approved project folder."
        } else {
            "The runtime cannot write to its project folder."
        },
    ));
    checks.push(match run("gh auth status") {
        Ok(r) => check(
            "GitHub login (optional)",
            r.exit_code == Some(0),
            if r.exit_code == Some(0) {
                "GitHub CLI authentication works in this environment."
            } else {
                "GitHub CLI is absent or has no usable login here. API connection authentication is separate."
            },
        ),
        Err(e) => check(
            "GitHub login (optional)",
            false,
            format!("Optional CLI check could not run: {}", error_text(&e)),
        ),
    });
    let mut inventory_found = None;
    if scan {
        let r = run(&format!("sh -c {}", quote_runtime_arg(INVENTORY)))
            .map_err(|e| (error_text(&e), checks.clone()))?;
        inventory_found = ok(&r).then(|| inventory(&r.stdout));
        checks.push(check(
            "Installed commands",
            inventory_found.is_some(),
            inventory_found.as_ref().map_or_else(
                || "Could not inspect the runtime PATH.".to_owned(),
                |i| format!(
                    "{} commands visible on PATH. All are available without individual registration. SSH aliases are configuration hints, not authentication tests.",
                    i["commands"].as_array().map_or(0, Vec::len)
                ),
            ),
        ));
    }
    // Node's `command ? … : undefined`: an empty command is no check.
    let custom = match command.filter(|c| !c.is_empty()) {
        Some(cmd) => Some(run(cmd).map_err(|e| (error_text(&e), checks.clone()))?),
        None => None,
    };
    if let Some(r) = &custom {
        checks.push(check(
            "Your runtime check",
            ok(r),
            if r.exit_code == Some(0) {
                "Command succeeded in this environment."
            } else {
                "Command failed in this environment; see its redacted output."
            },
        ));
    }
    let status = if !writable {
        "not_authorized"
    } else if custom.as_ref().is_some_and(|r| !ok(r)) {
        "check_failed"
    } else {
        "ready"
    };
    let mut out = json!({
        "status": status,
        "summary": if writable {
            "Execution and project access work. Account and runtime checks are listed below."
        } else {
            "Fix folder access before starting work."
        },
        "checks": checks,
    });
    if let Some(i) = inventory_found {
        out["inventory"] = i;
    }
    if let Some(r) = custom {
        out["result"] = json!({
            "exitCode": r.exit_code,
            "stdout": head(&r.stdout),
            "stderr": head(&r.stderr),
            "timedOut": r.timed_out,
        });
    }
    Ok(out)
}

/// The write probe of an enabled maintenance runtime (`roots` resolved and
/// checked by the caller): `None` when it could not be launched at all.
pub(super) async fn maintenance(
    roots: Vec<String>,
    host_services: bool,
    ssh_agent: bool,
    host: HostShell,
) -> Result<Option<ShellExecResult>, Failure> {
    let root = roots.first().cloned().unwrap_or_default();
    let command = format!(
        "{} {}",
        write_probe("\"$1/.companion-probe-$$\"", "runtime-write-ok"),
        // `sh -c script sh root`: the root is `$1`.
        ["sh", &root].map(quote_runtime_arg).join(" ")
    );
    let options = ExecOptions {
        timeout: Some(std::time::Duration::from_secs(10)),
        allowed_cwd_roots: Some(roots.clone()),
        extra_read_write: roots,
        allow_network: host_services,
        allow_host_usb: host_services,
        allow_host_ssh_agent: Some(ssh_agent),
        sandbox_mode: host.sandbox_mode,
        ssh_agent_enabled: host.ssh_agent,
        cli_runtimes: host.cli_runtimes,
        ..ExecOptions::default()
    };
    tokio::task::spawn_blocking(move || exec::exec(&command, &root, &options).ok())
        .await
        .map_err(|e| Failure::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    #[test]
    fn probe_output_limit_counts_utf16_units_without_splitting_utf8() {
        for count in [7999, 8000, 8001] {
            let input = "x".repeat(count);
            assert_eq!(head(&input).len(), count.min(8000));
        }
        let input = format!("{}\u{10000}tail", "x".repeat(7998));
        assert_eq!(head(&input), format!("{}\u{10000}", "x".repeat(7998)));
    }

    #[test]
    fn inventory_caps_commands_at_the_node_boundary() {
        for count in [0, 4095, 4096, 4097] {
            let mut input = String::new();
            for i in 0..count {
                writeln!(input, "/tools\ncmd{i:04}").unwrap();
            }
            input.push_str("\nHost retained-after-cap\n");
            let got = inventory(&input);
            assert_eq!(got["commands"].as_array().unwrap().len(), count.min(4096));
            assert_eq!(got["truncated"], count >= 4096);
            assert_eq!(got["sshAliases"], json!(["retained-after-cap"]));
        }
    }

    #[test]
    fn inventory_uses_utf16_order_and_first_path_entry() {
        // U+10000 sorts before U+E000 in JavaScript, unlike UTF-8 order.
        let got = inventory("/first\n\u{e000}\n/first\n\u{10000}\n/second\n\u{10000}\n\n");
        assert_eq!(
            got["commands"],
            json!([
                {"name": "\u{10000}", "path": "/first/\u{10000}"},
                {"name": "\u{e000}", "path": "/first/\u{e000}"},
            ])
        );
    }

    #[test]
    fn inventory_rejects_ssh_patterns_and_keeps_literal_aliases() {
        let got = inventory(
            "\nHost z z *.example !neg bad/name _leading\n  hOsT alpha db-1 db_2 db.3 # ignored\r\nHostName ignored\nHost alpha\n",
        );
        assert_eq!(got["commands"], json!([]));
        assert_eq!(
            got["sshAliases"],
            json!(["alpha", "db-1", "db.3", "db_2", "z"])
        );
        assert_eq!(got["truncated"], false);
    }

    /// The inventory program's rules on a known PATH: sorted per
    /// directory, the first of a name kept, directories and plain files
    /// skipped, aliases read from `~/.ssh/config` as data.
    #[test]
    fn inventory_follows_the_node_program() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, home) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("h"),
        );
        for d in [&a, &b, &home.join(".ssh")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let exe = |p: std::path::PathBuf| {
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        };
        exe(a.join("zed"));
        exe(a.join("Alpha"));
        exe(a.join(".hidden"));
        exe(b.join("zed"));
        exe(b.join("beta"));
        std::fs::write(b.join("plain"), "x").unwrap();
        std::fs::create_dir(b.join("sub")).unwrap();
        std::fs::write(
            home.join(".ssh/config"),
            "Host web db # two\n  host *.x bad!name\nHostName ignored\nHost zz\r\n",
        )
        .unwrap();
        let path = format!("{}::{}", a.display(), b.display());
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", INVENTORY])
            .env("PATH", &path)
            .env("HOME", &home)
            .output()
            .unwrap();
        let got = inventory(&String::from_utf8(out.stdout).unwrap());
        let names: Vec<&str> = got["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [".hidden", "Alpha", "zed", "beta"]);
        assert_eq!(
            got["commands"][2]["path"],
            json!(format!("{}/zed", a.display()))
        );
        assert_eq!(got["sshAliases"], json!(["db", "web", "zz"]));
        assert_eq!(got["truncated"], json!(false));
    }
}
