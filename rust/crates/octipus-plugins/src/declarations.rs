//! What a package declares, in the words the admin reads before agreeing
//! (Node's `src/shared/plugin-declarations.ts` `declarationItems`), and how
//! this host holds its network (`networkStatus`, `sandbox-policy.ts`).

use std::io::Read as _;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::manifest::{PLUGIN_MODEL_CLI_TOOLS_APPROVAL, format_store_bytes, runtime_of};

/// `MODEL_CLI_TOOLS_WARNING`.
pub const MODEL_CLI_TOOLS_WARNING: &str = "Its model calls may run on CLI agents with their own tools (shell, files) as the Octipus server user; only approve if its prompts never carry outside data.";
pub(crate) const IN_PROCESS_NOTE: &str =
    "Runs in the server process: no sandbox, so it has the server's network, files and data.";
const PAGE_EGRESS_NOTE: &str = "A page can send what it shows to any website: it can navigate to any address with that data in the URL. Custom plugin pages receive Public data only. Owner-approved higher levels use chat or the Octipus protected view.";
const NOT_SANDBOXED_NOTE: &str = "plugins.sandbox is off and no sandbox wraps it: it runs as the Octipus server's user, and can read that user's files, the server's environment (its database URL and master key) and connect anywhere. Only a plugin that is not from the marketplace can run this way.";
const NETWORK_NOT_ENFORCED_NOTE: &str = "Network not enforced on this host: no sandbox takes direct network away, so nothing stops it from connecting anywhere.";
const AGENT_RUN_NOTE: &str = "agent:run starts background agent runs as the user who asks (from a write tool only): the host's own agent of a role, with web search, the user's knowledge and documents (no shell, messages or mail), unattended (nothing is asked; an ASK is refused), for up to 20 minutes and plugins.hostAgentRunTokens tokens a run, counted in the user's daily plugin allowance and spend budgets. The package gets only the run's id and its final text.";
const DOCUMENTS_WRITE_NOTE: &str = "documents:write creates text documents in the user's Documents and updates the ones this package created, as that user, marked with the package and tool that made them.";
const MAIL_READ_NOTE: &str = "mail:read lists and reads the user's mail: the Mail module's mailboxes (each message at its own protection level) and the connected Gmail or Microsoft 365 inbox (counted as level 4: it carries no level). Messages above what the plugin may see stay hidden.";
const MAIL_DRAFT_NOTE: &str = "mail:draft saves drafts as the user, marked with the plugin that wrote them. It never sends: the user reviews and sends a draft from Octipus or their mail app. A plugin that only drafts keeps its full protection level. A draft in the connected Gmail or Microsoft 365 inbox is stored at Google or Microsoft, like everything in that inbox.";
const MAIL_SEND_NOTE: &str = "mail:send sends mail as the user to any address, from an external tool only (each call is asked about by the user's permission rules; a schedule or event never sends): one message per approved call, at most 20 an hour. What it sends leaves the house, so the plugin is limited to data at protection level 1.";
const CALENDAR_NOTE: &str = "The calendars connected in Settings → Integrations (Google, Microsoft 365), in the personal workspace only. Events carry no protection level of their own: they count as the level an admin sets (plugins.calendarProtectionLevel, default 3). calendar:write adds events and changes only the ones this plugin added.";
const DASHBOARD_NOTE: &str = "Octipus draws a dashboard itself: no code of the plugin runs in the browser. Each widget shows what one of the plugin's read tools returns, called as the user who opens it, with the arguments listed here and no access to the user's Octipus data; text is shown as text, and a link only to a public host the plugin declares.";
const STORE_NOTE: &str = "Octipus keeps this data for each user apart: the plugin only ever reaches the data of the user it acts for, never another user's. Each user can delete theirs in Settings → My plugin usage; uninstalling the plugin deletes everyone's.";
const EGRESS_SCOPES: [&str; 5] = [
    "web:read",
    "model:complete",
    "agent:run",
    "mail:send",
    "connections:read",
];

/// `HOST_SCOPE_WORDS`.
#[must_use]
pub fn host_scope_words(scope: &str) -> Option<&'static str> {
    Some(match scope {
        "notes:read" => "Reads your notes",
        "notes:write" => "Writes notes",
        "tasks:read" => "Reads your tasks",
        "tasks:write" => "Creates tasks",
        "documents:read" => "Reads your documents",
        "documents:write" => "Creates and updates documents",
        "notify" => "Sends you notifications",
        "web:read" => "Fetches web pages through Octipus",
        "model:complete" => "Uses your AI model",
        "agent:run" => "Starts background agent runs as you",
        "store:read" => "Reads the data it keeps for you",
        "store:write" => "Keeps data for you",
        "mail:read" => "Reads your mail",
        "mail:draft" => "Saves mail drafts (never sends them)",
        "mail:send" => "Sends mail as you",
        "calendar:read" => "Reads your calendar",
        "connections:read" => {
            "Reads exact API paths from admin-approved named connections; credentials stay in the trusted client"
        }
        "calendar:write" => "Adds events to your calendar and changes the ones it added",
        "repos:collect" => {
            "Reads Git history and approved connections in the background, within folders and connections an admin approved"
        }
        _ => return None,
    })
}

/// `plugins.sandbox` and the runner this host has (`PluginSandboxHost`).
#[derive(Debug, Clone)]
pub struct SandboxHost {
    /// `plugins.sandbox` is not `off`.
    pub required: bool,
    /// `bwrap`, `firejail`, `sandbox-exec`, or none.
    pub runner: Option<String>,
    /// Why no runner works, when none does.
    pub unavailable: Option<String>,
}

/// The runner a `wasm` package always has: the runtime itself is the sandbox.
pub const WASM_RUNNER: &str = "wasmtime";

/// Why a package whose server is started with Node (or Bun or Deno) is refused (D14).
pub const NODE_SERVER_PROBLEM: &str = "Its server runs on Node.js, which Octipus does not run. Use a version built for WebAssembly (runtime \"wasm\") or Python";

/// Whether `command` names a JavaScript runtime or its package runner: `node`,
/// `/usr/bin/node`, `node22`, `npx`.
fn is_js_runtime(command: &str) -> bool {
    let name = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    matches!(
        name.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '-')),
        "node"
            | "nodejs"
            | "npm"
            | "npx"
            | "corepack"
            | "pnpm"
            | "pnpx"
            | "yarn"
            | "yarnpkg"
            | "tsx"
            | "ts-node"
            | "bun"
            | "bunx"
            | "deno"
    )
}

/// Whether a command line starts a JavaScript runtime, itself or through `env` or `sh -c`.
fn starts_js_runtime(command: &str, args: &[String]) -> bool {
    let name = command.rsplit('/').next().unwrap_or(command);
    is_js_runtime(command)
        || match name {
            "env" => args
                .iter()
                .flat_map(|a| a.split_whitespace())
                .find(|a| !a.starts_with('-') && !a.contains('='))
                .is_some_and(is_js_runtime),
            "sh" | "bash" | "dash" | "zsh" | "ash" | "ksh" => args
                .iter()
                .skip_while(|a| !(a.starts_with('-') && a.ends_with('c')))
                .nth(1)
                .is_some_and(|script| {
                    script
                        .split(|c: char| c.is_whitespace() || ";&|()".contains(c))
                        .any(is_js_runtime)
                }),
            _ => false,
        }
}

/// [`NODE_SERVER_PROBLEM`] when the manifest's server command is a JavaScript runtime, or,
/// given the package directory, a script of the package that asks for one in its first line.
#[must_use]
pub fn node_server_problem(m: &Value, dir: Option<&Path>) -> Option<&'static str> {
    let server = m.get("server").filter(|_| runtime_of(m) == "package")?;
    let command = server.get("command").and_then(Value::as_str)?;
    let script = || {
        let file = dir.filter(|_| command.contains('/') && !command.starts_with('/'))?;
        let mut head = Vec::new();
        std::fs::File::open(file.join(command))
            .ok()?
            .take(256)
            .read_to_end(&mut head)
            .ok()?;
        let head = String::from_utf8_lossy(&head).into_owned();
        let mut words = head.lines().next()?.strip_prefix("#!")?.split_whitespace();
        let interpreter = words.next()?.to_owned();
        let args: Vec<String> = words.map(str::to_owned).collect();
        Some(starts_js_runtime(&interpreter, &args))
    };
    (starts_js_runtime(command, &strs(server, "args")) || script() == Some(true))
        .then_some(NODE_SERVER_PROBLEM)
}

/// `pluginSandboxPlan`: `(required, runner, problem)`. A `wasm` package runs
/// in wasmtime (`crate::wasm`), never as a process, so it needs no OS runner.
#[must_use]
pub fn sandbox_plan(
    m: &Value,
    origin: Option<&Value>,
    host: &SandboxHost,
) -> (bool, Option<String>, Option<String>) {
    if runtime_of(m) == "wasm" || crate::in_process::is_wasm_in_process(m) {
        return (true, Some(WASM_RUNNER.to_owned()), None);
    }
    if let Some(problem) = node_server_problem(m, None) {
        return (true, None, Some(problem.to_owned()));
    }
    let marketplace =
        origin.and_then(|o| o.get("source")).and_then(Value::as_str) == Some("marketplace");
    let required = marketplace || host.required;
    if !required {
        return (false, None, None);
    }
    if let Some(runner) = &host.runner {
        return (true, Some(runner.clone()), None);
    }
    let why = if marketplace {
        "a plugin from the marketplace always runs in a sandbox"
    } else {
        "plugins.sandbox is required"
    };
    (
        true,
        None,
        Some(format!(
            "Not sandboxed on this host, so it does not run ({why}): {}",
            host.unavailable.as_deref().unwrap_or("no sandbox runner")
        )),
    )
}

/// Why a host that serves no JavaScript leaves an in-process plugin off (D14).
pub const IN_PROCESS_RUST_PROBLEM: &str = "Runtime \"in-process\" runs JavaScript inside the server process, which this server never loads; it stays installed but disabled";

fn strs(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `networkStatus` of the Rust host: a `wasm` plugin runs here, a
/// JavaScript `in-process` one never does, a wasm `in-process` one has no network.
#[must_use]
pub fn network_status(m: &Value, origin: Option<&Value>, host: &SandboxHost) -> Value {
    if runtime_of(m) == "in-process" {
        if crate::in_process::is_wasm_in_process(m) {
            return json!({ "state": "offline", "detail": "No network: the in-process component gets no sockets and no HTTP." });
        }
        return json!({ "state": "refused", "detail": IN_PROCESS_RUST_PROBLEM });
    }
    let mut hosts = strs(m, "network");
    if !strs(m, "host").is_empty() {
        hosts.push("the Octipus host API".to_owned());
    }
    if runtime_of(m) == "wasm" {
        // The wasm runtime (crate::wasm) has no sockets: outbound HTTP only to the declared hosts.
        return if hosts.is_empty() {
            json!({ "state": "offline", "detail": "No network: the wasm runtime gives the component no sockets." })
        } else {
            json!({ "state": "restricted", "detail": format!("Only {}: the wasm runtime gives the component no sockets, and its HTTP reaches only the declared hosts.", hosts.join(", ")) })
        };
    }
    let (_, runner, problem) = sandbox_plan(m, origin, host);
    if let Some(problem) = problem {
        return json!({ "state": "refused", "detail": problem });
    }
    if let Some(runner) = runner {
        return if hosts.is_empty() {
            json!({ "state": "offline", "detail": format!("No network: the sandbox ({runner}) runs the server without one.") })
        } else {
            json!({ "state": "restricted", "detail": format!("Only {}: the sandbox ({runner}) has no direct network, and the egress proxy allows only the declared hosts.", hosts.join(", ")) })
        };
    }
    let why = "plugins.sandbox is off, so the server runs unsandboxed as the Octipus server's user";
    if hosts.is_empty() {
        json!({ "state": "not_enforced", "detail": format!("Network not enforced on this host: {why}, and nothing stops it from connecting.") })
    } else {
        json!({ "state": "not_enforced", "detail": format!("Network not enforced on this host: {why}. It is pointed at an egress proxy that allows only {}, but it can still connect directly.", hosts.join(", ")) })
    }
}

/// `egressReadWarning`.
pub(crate) fn egress_read_warning(scopes: &[String], pages: bool) -> Option<String> {
    let mut out: Vec<&str> = scopes
        .iter()
        .map(String::as_str)
        .filter(|s| EGRESS_SCOPES.contains(s))
        .collect();
    if pages {
        out.push("its pages");
    }
    let reads: Vec<&str> = scopes
        .iter()
        .map(String::as_str)
        .filter(|s| s.ends_with(":read") && *s != "web:read" && *s != "store:read")
        .collect();
    if out.is_empty() || reads.is_empty() {
        return None;
    }
    let tail = if scopes
        .iter()
        .any(|s| ["web:read", "model:complete", "agent:run", "mail:send"].contains(&s.as_str()))
    {
        "These outbound capabilities limit it to protection level 1."
    } else {
        "By default it is limited to protection level 1. Named connections can support owner-approved Internal data through Data access and the protected view."
    };
    Some(format!(
        "With {} and {} together, this package can send what it reads anywhere. {tail}",
        out.join(" and "),
        reads.join(", ")
    ))
}

/// `broadWildcardNote`.
fn broad_wildcard_note(host: &str) -> Option<String> {
    let rest = host.strip_prefix("*.")?;
    let domain = match rest.rsplit_once(':') {
        Some((d, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => d,
        _ => rest,
    };
    (domain.split('.').count() < 3).then(|| {
        format!("{host} covers every name under {domain}; if anyone can register one there (as with *.github.io or *.co.uk), the package can reach sites nobody vetted.")
    })
}

fn item(id: &str, kind: &str, label: &str, detail: &str, guidance: Option<&str>) -> Value {
    let mut o = Map::new();
    o.insert("id".into(), id.into());
    o.insert("kind".into(), kind.into());
    o.insert("label".into(), label.into());
    o.insert("detail".into(), detail.into());
    if let Some(g) = guidance.filter(|g| !g.is_empty()) {
        o.insert("guidance".into(), g.into());
    }
    Value::Object(o)
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The row names of a provider's models.
pub(crate) fn provider_models(package: &str, provider: &Value) -> String {
    list(provider, "models")
        .iter()
        .filter_map(Value::as_str)
        .map(|m| octipus_models::registry::plugin_model_name(package, m))
        .collect::<Vec<_>>()
        .join(", ")
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// `declarationItems(permissions, manifest, hostEnforcement)`, with the host
/// enforcement as `(runner, refused)`.
#[must_use]
#[allow(clippy::too_many_lines)] // Node's item list, in Node's order
pub fn declaration_items(
    p: &Value,
    manifest: &Value,
    host: Option<(Option<&str>, Option<&str>)>,
) -> Vec<Value> {
    let host_scopes = strs(p, "host");
    let pages = list(p, "pages");
    let egress = egress_read_warning(&host_scopes, !pages.is_empty());
    let in_process = s(p, "runtime") == "in-process";
    let mut items = Vec::new();
    // runtimeItem
    items.push(if in_process {
        item("runtime", "runtime", "Runs inside the Octipus server process", "runtime: in-process", Some(IN_PROCESS_NOTE))
    } else {
        match host {
            _ if s(p, "runtime") == "wasm" => item("runtime", "runtime", &format!("Runs as a WebAssembly component in a sandbox ({WASM_RUNNER})"), "runtime: wasm", None),
            None => item("runtime", "runtime", "Runs as a separate program", "runtime: package", Some("Sandboxed where the host has a sandbox runner; the host you install it on says whether it has one.")),
            Some((Some(runner), _)) => item("runtime", "runtime", &format!("Runs as a separate program in a sandbox ({runner})"), "runtime: package", None),
            Some((None, Some(refused))) => item("runtime", "runtime", "NOT sandboxed on this host, so it does not run here", "runtime: package", Some(refused)),
            Some((None, None)) => item("runtime", "runtime", "NOT sandboxed on this host", "runtime: package", Some(NOT_SANDBOXED_NOTE)),
        }
    });
    if in_process {
        items.push(item(
            "in-process",
            "in-process",
            "Has the server's full authority",
            "Needs its own approval (approveInProcess) for this content",
            Some(IN_PROCESS_NOTE),
        ));
    }
    // networkItems
    let enforced = !in_process && host.is_some_and(|h| h.0.is_some());
    let unenforced = host.is_some() && !enforced;
    let network = strs(p, "network");
    if network.is_empty() {
        if unenforced {
            items.push(item(
                "network:none",
                "network",
                "Network not enforced on this host",
                "network: []",
                Some(&format!(
                    "It declares no network. {NETWORK_NOT_ENFORCED_NOTE}"
                )),
            ));
        } else {
            let label = if enforced {
                "No network access of its own"
            } else {
                "Declares no network access"
            };
            items.push(item("network:none", "network", label, "network: []", None));
        }
    }
    for h in &network {
        let guidance: Vec<String> = [
            broad_wildcard_note(h),
            unenforced.then(|| NETWORK_NOT_ENFORCED_NOTE.to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect();
        items.push(item(
            &format!("network:{h}"),
            "network",
            &format!("Connects to {h}"),
            h,
            Some(&guidance.join(" ")),
        ));
    }
    for scope in &host_scopes {
        let sc = scope.as_str();
        let reads = sc.ends_with(":read") && sc != "web:read" && sc != "store:read";
        let guidance: Vec<&str> = [
            (sc == "agent:run").then_some(AGENT_RUN_NOTE),
            (sc == "documents:write").then_some(DOCUMENTS_WRITE_NOTE),
            (sc == "mail:read").then_some(MAIL_READ_NOTE),
            (sc == "mail:draft").then_some(MAIL_DRAFT_NOTE),
            (sc == "mail:send").then_some(MAIL_SEND_NOTE),
            (sc == "calendar:read" || sc == "calendar:write").then_some(CALENDAR_NOTE),
            egress
                .as_deref()
                .filter(|_| EGRESS_SCOPES.contains(&sc) || reads),
        ]
        .into_iter()
        .flatten()
        .collect();
        let label =
            host_scope_words(sc).map_or_else(|| format!("Host API scope {sc}"), str::to_owned);
        items.push(item(
            &format!("host:{sc}"),
            "host",
            &label,
            sc,
            Some(&guidance.join(" ")),
        ));
    }
    for tool in list(p, "tools") {
        let (name, effect) = (s(tool, "name"), s(tool, "effect"));
        let description = manifest
            .get("tools")
            .and_then(|t| t.get(name))
            .map(|d| s(d, "description"))
            .filter(|d| !d.is_empty());
        let detail = description.map_or_else(|| effect.to_owned(), |d| format!("{effect}: {d}"));
        let guidance = (effect == "external").then_some("An external tool acts outside Octipus (sends, posts, pays); each call follows the user's permission rules.");
        items.push(item(
            &format!("tool:{name}"),
            "tool",
            &format!("Tool {name} ({effect})"),
            &detail,
            guidance,
        ));
    }
    let c = p.get("contributions").cloned().unwrap_or(Value::Null);
    let roles = |r: Option<&Value>| match r.and_then(Value::as_array) {
        Some(r) => format!(
            "roles {}",
            r.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => "every agent".to_owned(),
    };
    for x in list(&c, "commands") {
        let name = s(x, "name");
        let description = list(manifest, "commands")
            .iter()
            .find(|d| s(d, "name") == name)
            .map(|d| s(d, "description"))
            .filter(|d| !d.is_empty());
        let detail = format!(
            "→ {}{}",
            s(x, "tool"),
            description.map(|d| format!(": {d}")).unwrap_or_default()
        );
        items.push(item(
            &format!("command:{name}"),
            "command",
            &format!("Slash command /{name}"),
            &detail,
            None,
        ));
    }
    for x in list(&c, "schedules") {
        let input = x
            .get("input")
            .map(|i| format!(" with {}", octipus_models::js::stringify(i)))
            .unwrap_or_default();
        items.push(item(
            &format!("schedule:{}", s(x, "id")),
            "schedule",
            &format!("Runs on a schedule ({})", s(x, "id")),
            &format!("{} UTC → {}{input}", s(x, "cron"), s(x, "tool")),
            Some("Runs unattended as the admin who installs it: a write tool needs that admin's ALLOW rule, an external one never runs."),
        ));
    }
    let events = list(&c, "events");
    let mut ons: Vec<&str> = Vec::new();
    for e in events {
        if !ons.contains(&s(e, "on")) {
            ons.push(s(e, "on"));
        }
    }
    for on in ons {
        let tools: Vec<&str> = events
            .iter()
            .filter(|e| s(e, "on") == on)
            .map(|e| s(e, "tool"))
            .collect();
        items.push(item(
            &format!("event:{on}"),
            "event",
            &format!("Reacts to {on}"),
            &format!("→ {}", tools.join(", ")),
            None,
        ));
    }
    if let Some(prompt) = c.get("prompt").filter(|v| !v.is_null()) {
        let sha = prompt
            .get("sha256")
            .and_then(Value::as_str)
            .map(|h| format!(", sha256 {h}"))
            .unwrap_or_default();
        items.push(item(
            "prompt",
            "prompt",
            "Adds text to agents' instructions",
            &format!("{} ({}){sha}", s(prompt, "file"), roles(prompt.get("roles"))),
            Some("The text goes into the instructions of every user's agents of those roles. Read it in full before agreeing."),
        ));
    }
    if let Some(context) = c.get("context").filter(|v| !v.is_null()) {
        items.push(item(
            "context",
            "context",
            "Adds context to agent turns",
            &format!("{} ({})", s(context, "tool"), roles(context.get("roles"))),
            Some("The tool receives the message of every turn of every user of those roles."),
        ));
    }
    for page in pages {
        let guidance = egress.as_ref().map_or_else(
            || PAGE_EGRESS_NOTE.to_owned(),
            |e| format!("{PAGE_EGRESS_NOTE} {e}"),
        );
        items.push(item(
            &format!("page:{}", s(page, "path")),
            "page",
            &format!("Adds the page \"{}\"", s(page, "title")),
            &format!("/{} → {}", s(page, "path"), s(page, "entry")),
            Some(&guidance),
        ));
    }
    if let Some(ui) = p.get("ui").filter(|v| !v.is_null()) {
        let sha = ui
            .get("sha256")
            .and_then(Value::as_str)
            .map(|h| format!(", sha256 {h}"))
            .unwrap_or_default();
        items.push(item(
            "ui",
            "page",
            "Serves its page files",
            &format!("{}/{sha}", s(ui, "dir")),
            None,
        ));
    }
    for d in list(p, "dashboards") {
        let widgets: Vec<String> = list(d, "widgets")
            .iter()
            .map(|w| {
                let input = w
                    .get("input")
                    .map(|i| format!(" {}", octipus_models::js::stringify(i)))
                    .unwrap_or_default();
                format!(
                    "{} ({}) ← {}{input}",
                    s(w, "title"),
                    s(w, "type"),
                    s(w, "tool")
                )
            })
            .collect();
        items.push(item(
            &format!("dashboard:{}", s(d, "id")),
            "dashboard",
            &format!("Adds the dashboard \"{}\"", s(d, "title")),
            &widgets.join("; "),
            Some(DASHBOARD_NOTE),
        ));
    }
    for comp in list(p, "companions") {
        let optional = if comp.get("optional") == Some(&Value::Bool(true)) {
            "optional "
        } else {
            ""
        };
        items.push(item(
            &format!("companion:{}", s(comp, "id")),
            "companion",
            &format!("Includes {optional}companion service \"{}\"", s(comp, "title")),
            &octipus_models::js::stringify(comp),
            Some(&format!(
                "Manual installation on {}. Runs outside the plugin sandbox. Approving this package does not install or start the companion; uninstalling the plugin does not remove it.",
                s(comp, "runsOn")
            )),
        ));
    }
    for provider in list(p, "providers") {
        let models = provider_models(s(p, "name"), provider);
        let hosts = strs(p, "network");
        let onward = if hosts.is_empty() {
            "it declares no network host".to_owned()
        } else {
            format!("and from it to {}", hosts.join(", "))
        };
        // What a plugin model receives: it is a remote model, so never level 3
        // or 4, and only level 1 where the package's level is 1.
        let public_only = !pages.is_empty()
            || host_scopes
                .iter()
                .any(|x| crate::service::EGRESS_HOST_SCOPES.contains(&x.as_str()))
            || p.get("maxProtection").and_then(Value::as_u64) <= Some(1);
        let level = if public_only { 1 } else { 2 };
        // A later data approval goes by reach alone, so it can lift that 1.
        let raisable = if public_only
            && crate::service::approvable_maximum(!hosts.is_empty(), &host_scopes) > 1
        {
            ", or 2 once an administrator approves that for this package"
        } else {
            ""
        };
        items.push(item(
            &format!("provider:{}", s(provider, "id")),
            "provider",
            &format!("Provides AI models: {models}"),
            &format!("Conversations sent to these models go to this plugin, {onward}"),
            Some(&format!(
                "These models serve only the lanes an administrator binds them to (never the chat's own agent, never as a backup). They receive content up to protection level {level}{raisable}, never Confidential or Restricted content (3 and 4), whatever level the package itself may see."
            )),
        ));
    }
    let secrets = strs(p, "secrets");
    if !secrets.is_empty() {
        let detail: Vec<String> = secrets
            .iter()
            .map(
                |k| match list(manifest, "secrets").iter().find(|x| s(x, "key") == k) {
                    Some(x) => format!(
                        "{k} (\"{}\"{})",
                        s(x, "label"),
                        if x.get("required") == Some(&Value::Bool(true)) {
                            ", required"
                        } else {
                            ""
                        }
                    ),
                    None => k.clone(),
                },
            )
            .collect();
        items.push(item(
            "secrets",
            "secret",
            &format!("Asks you for these secrets: {}", secrets.join(", ")),
            &detail.join("; "),
            Some("You enter them; the package gets each one as an environment variable of its server, and whatever it can reach with them."),
        ));
    }
    let settings = strs(p, "settings");
    if !settings.is_empty() {
        items.push(item(
            "settings",
            "setting",
            &format!("Asks you for these settings: {}", settings.join(", ")),
            &settings.join(", "),
            None,
        ));
    }
    if let Some(store) = p.get("store").filter(|v| !v.is_null()) {
        let quota = store
            .get("quotaBytes")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let scopes: Vec<&str> = host_scopes
            .iter()
            .map(String::as_str)
            .filter(|x| x.starts_with("store:"))
            .collect();
        let scopes = if scopes.is_empty() {
            "no store scope".to_owned()
        } else {
            scopes.join(", ")
        };
        items.push(item(
            "store",
            "store",
            &format!(
                "Keeps up to {} of its own data per user",
                format_store_bytes(quota)
            ),
            &format!("store: up to {quota} bytes per user ({scopes})"),
            Some(STORE_NOTE),
        ));
    }
    if p.get("trustedInput") == Some(&Value::Bool(true)) {
        let reason = manifest
            .get("model")
            .map(|m| s(m, "reason"))
            .filter(|r| !r.is_empty())
            .map(|r| format!(": \"{r}\""))
            .unwrap_or_default();
        items.push(item(
            PLUGIN_MODEL_CLI_TOOLS_APPROVAL,
            "model-cli-tools",
            "Asks to run its model calls on CLI lanes",
            &format!("model.trustedInput{reason}"),
            Some(MODEL_CLI_TOOLS_WARNING),
        ));
    }
    let level = p
        .get("maxProtection")
        .map(Value::to_string)
        .unwrap_or_default();
    let guidance = (!pages.is_empty()).then_some(
        "Level 1 at most, whatever it declares: its pages can send what they show to any website.",
    );
    items.push(item(
        "protection",
        "protection",
        &format!("Sees data up to protection level {level}"),
        &format!("maxProtection {level}"),
        guidance,
    ));
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_servers_are_told_from_others() {
        let problem = |command: &str, args: &[&str]| {
            let m = json!({ "server": { "command": command, "args": args } });
            node_server_problem(&m, None).is_some()
        };
        for (command, args) in [
            ("node", &["server.mjs"][..]),
            ("/usr/local/bin/node", &[]),
            ("nodejs", &[]),
            ("node22", &[]),
            ("node-20.1", &[]),
            ("npx", &["some-server"]),
            ("bun", &["run"]),
            ("deno", &[]),
            ("env", &["node", "server.mjs"]),
            ("/usr/bin/env", &["-S", "A=1", "node"]),
            ("sh", &["-c", "cd app && exec node server.mjs"]),
            ("bash", &["-lc", "npx x"]),
        ] {
            assert!(problem(command, args), "{command} {args:?}");
        }
        for (command, args) in [
            ("python3", &["server.py"][..]),
            ("python3", &["node.py"]),
            ("python3", &["-c", "print('node')"]),
            ("./bin/node-exporter", &[]),
            ("env", &["python3", "node"]),
            ("sh", &["node.sh"]),
            ("sh", &["-c", "python3 server.py"]),
        ] {
            assert!(!problem(command, args), "{command} {args:?}");
        }
        let wasm = json!({ "runtime": "wasm", "server": { "command": "node" } });
        assert!(node_server_problem(&wasm, None).is_none());

        let dir = tempfile::tempdir().unwrap();
        let m = json!({ "server": { "command": "./run" } });
        for (first, refused) in [
            ("#!/usr/bin/env node", true),
            ("#!/usr/bin/env -S node --x", true),
            ("#!/usr/bin/env python3", false),
            ("node", false),
        ] {
            std::fs::write(dir.path().join("run"), format!("{first}\nnode\n")).unwrap();
            let got = node_server_problem(&m, Some(dir.path())).is_some();
            assert_eq!(got, refused, "{first}");
        }
    }

    #[test]
    fn wildcard_and_egress_read_like_node() {
        assert!(broad_wildcard_note("*.github.io").is_some());
        assert!(broad_wildcard_note("*.api.example.com:8443").is_none());
        let w = egress_read_warning(&["notes:read".into(), "web:read".into()], false);
        assert_eq!(
            w.as_deref(),
            Some(
                "With web:read and notes:read together, this package can send what it reads anywhere. These outbound capabilities limit it to protection level 1."
            )
        );
    }
}

#[cfg(test)]
mod provider_consent_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_consent_says_what_a_plugin_model_receives() {
        // `raisable`: an admin's data approval can take the models to 2.
        let says = |extra: Value, level: u8, raisable: bool| {
            let mut manifest = json!({
                "name": "acme", "version": "1.0.0", "runtime": "wasm",
                "providers": [{ "id": "acme", "tool": "complete", "models": [{ "id": "m" }] }],
            });
            let fields = manifest.as_object_mut().unwrap();
            fields.extend(extra.as_object().unwrap().clone());
            let permissions =
                crate::signing::package_permissions(&manifest, std::path::Path::new("."));
            let items = declaration_items(&permissions, &manifest, None);
            let provider = items.iter().find(|i| i["id"] == "provider:acme").unwrap();
            let text = provider["guidance"].as_str().unwrap();
            assert!(
                text.contains(&format!("up to protection level {level},")),
                "{extra}: {text}"
            );
            assert!(text.contains("(3 and 4)"), "{extra}: {text}");
            assert_eq!(
                text.contains("2 once an administrator approves"),
                raisable,
                "{extra}: {text}"
            );
        };
        // No host, nothing declared: the package's level is 4, its models' 2.
        says(json!({}), 2, false);
        says(json!({ "network": ["api.example.com"] }), 1, false);
        says(
            json!({ "network": ["api.example.com"], "maxProtection": 4 }),
            2,
            false,
        );
        says(json!({ "maxProtection": 1 }), 1, true);
        // A host scope that sends data out limits the package to 1. Those
        // that reach only chosen connections can be approved up to 2.
        says(json!({ "host": ["connections:read"] }), 1, true);
        says(json!({ "host": ["repos:collect"] }), 1, true);
        says(
            json!({ "host": ["connections:read"], "network": ["api.example.com"] }),
            1,
            false,
        );
        says(
            json!({ "host": ["connections:read", "model:complete"] }),
            1,
            false,
        );
    }
}
