//! The runtime part of the plugin manifest (`docs/PLUGIN-PACKAGES.md#runtimes`),
//! ported from `src/plugins/packages/manifest-runtime.ts` plus the `wasm`
//! runtime of decision D6 (`docs/plans/rust-port-plan.md` §5a, §8).
//!
//! - `package` (the default): an MCP server in the sandbox. `server` and
//!   `tools` are required (`tools` not when it declares `providers`); `entry`
//!   is refused.
//! - `in-process`: a trusted extension loaded into the server process. `entry`
//!   (one bundled `.mjs`/`.js` module) is required; `server`, `tools`,
//!   `network`, `maxProtection`, `settings` and `secrets` are refused, and the
//!   name has no `-`.
//! - `wasm`: a `wasm32-wasip2` component serving MCP over WASI stdio, run
//!   under `wasmtime`. `entry` names the `.wasm` file and `tools` is required;
//!   `server` is refused (the runtime starts the component). The remaining
//!   `package` fields keep their meaning, enforced by the runtime.
//!
//! Messages are the ones Node's `parseManifest` reports (upstream #626), so
//! both backends refuse the same manifests with the same text; the parity
//! check is `tests/plugin_runtime_parity.rs`. That includes zod's own texts,
//! which `parseManifest` leaves without the field name because they contain
//! a `:` ("Too big: …", "Invalid option: …").

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// How a plugin runs. Wire names match Node's `PLUGIN_RUNTIMES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginRuntime {
    Package,
    InProcess,
    Wasm,
}

/// Every runtime, in Node's `PLUGIN_RUNTIMES` order.
pub const PLUGIN_RUNTIMES: [PluginRuntime; 3] = [
    PluginRuntime::Package,
    PluginRuntime::InProcess,
    PluginRuntime::Wasm,
];

impl PluginRuntime {
    /// The manifest value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::InProcess => "in-process",
            Self::Wasm => "wasm",
        }
    }

    /// The runtime named `s`, if it is one.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        PLUGIN_RUNTIMES.into_iter().find(|r| r.as_str() == s)
    }

    /// The runtime a manifest declares, defaulted to `package`; `None` when
    /// `runtime` is present but not a known runtime.
    #[must_use]
    pub fn of(manifest: &Value) -> Option<Self> {
        match manifest.get("runtime") {
            None => Some(Self::Package),
            Some(v) => v.as_str().and_then(Self::parse),
        }
    }
}

/// A relative path of plain segments to the package's one code file. Which
/// extension fits which runtime is checked by [`runtime_problems`].
static ENTRY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[A-Za-z0-9_][A-Za-z0-9._-]*/){0,10}[A-Za-z0-9_][A-Za-z0-9._-]*\.(?:js|mjs|wasm)$",
    )
    .ok()
});

const ENTRY_SHAPE: &str = "entry: a relative path inside the package to the bundled ES module (.mjs or .js), such as dist/plugin.mjs, or for runtime \"wasm\" to the component (.wasm)";

/// Whether `entry` names a component. Case-sensitive like Node's `endsWith('.wasm')`.
#[allow(clippy::case_sensitive_file_extension_comparisons)] // Wire parity, including dotfiles.
fn is_wasm(entry: &str) -> bool {
    entry.ends_with(".wasm")
}

/// zod's name for the JSON type of `v`, as in "received null".
fn zod_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Problems with the `entry` field on its own (Node's zod field schema).
/// `Err` is a type failure, which makes zod skip the cross-field checks;
/// failed string checks do not.
fn entry_field_problems(entry: &Value) -> Result<Vec<String>, String> {
    let Some(e) = entry.as_str() else {
        return Err(format!(
            "Invalid input: expected string, received {}",
            zod_type(entry)
        ));
    };
    let mut out = Vec::new();
    // The pinned zod version measures strings in Unicode code points.
    if e.chars().count() > 300 {
        out.push("Too big: expected string to have <=300 characters".to_owned());
    }
    if !ENTRY_RE.as_ref().is_some_and(|re| re.is_match(e)) {
        out.push(ENTRY_SHAPE.to_owned());
    }
    if e.split('/').any(|seg| seg == "." || seg == "..") {
        out.push("entry: no . or .. segments".to_owned());
    }
    Ok(out)
}

/// Every problem with the runtime part of a manifest object, in Node's
/// order. Field problems come first; as with zod, a type failure of
/// `runtime` or `entry` skips the cross-field checks, a failed string check
/// on `entry` does not.
#[must_use]
pub fn runtime_problems(manifest: &Value) -> Vec<String> {
    let runtime = PluginRuntime::of(manifest);
    let mut out = Vec::new();
    if runtime.is_none() {
        out.push("Invalid option: expected one of \"package\"|\"in-process\"|\"wasm\"".to_owned());
    }
    // Like zod's `.optional()`, only an absent field is "not given"; an explicit
    // `null` is a value and fails the field check.
    let entry = manifest.get("entry");
    match entry.map(entry_field_problems) {
        None => {}
        Some(Ok(found)) => out.extend(found),
        Some(Err(type_failure)) => {
            out.push(type_failure);
            return out;
        }
    }
    // Zod collects every field problem before skipping object refinements.
    let Some(runtime) = runtime else {
        return out;
    };
    let entry = entry.and_then(Value::as_str);
    let has = |field: &str| manifest.get(field).is_some_and(|v| !v.is_null());
    let mut issue = |m: &str| out.push(m.to_owned());
    match runtime {
        PluginRuntime::Package => {
            if !has("server") {
                issue("server: required (how the host starts the package's MCP server)");
            }
            if !has("tools") && !has("providers") {
                issue("tools: required (declare at least one tool)");
            }
            if entry.is_some() {
                issue("entry: only for runtime \"in-process\" or \"wasm\"");
            }
        }
        PluginRuntime::Wasm => {
            match entry {
                None => issue("entry: required for runtime \"wasm\" (the .wasm component)"),
                Some(e) if !is_wasm(e) => {
                    issue("entry: for runtime \"wasm\" a .wasm component");
                }
                Some(_) => {}
            }
            if has("server") {
                issue(
                    "server: a wasm plugin is started by the runtime, not a command; remove server",
                );
            }
            if !has("tools") && !has("providers") {
                issue("tools: required (declare at least one tool)");
            }
        }
        PluginRuntime::InProcess => {
            match entry {
                None => issue(
                    "entry: required for runtime \"in-process\" (the module exporting the extension factory)",
                ),
                Some(e) if is_wasm(e) => {
                    issue("entry: for runtime \"in-process\" the bundled ES module (.mjs or .js)");
                }
                Some(_) => {}
            }
            let name = manifest.get("name").and_then(Value::as_str).unwrap_or("");
            if name.contains('-') {
                issue(
                    "name: an in-process plugin's name is lower-case letters and digits (its tools are named ext_<name>__<id>)",
                );
            }
            if has("server") {
                issue("server: an in-process plugin starts no server; remove server");
            }
            if has("tools") {
                issue(
                    "tools: an in-process plugin registers its tools with octi.registerTool (each with its effect); remove tools",
                );
            }
            if has("network") {
                issue(
                    "network: an in-process plugin has the server's network, so declared hosts would limit nothing; remove network",
                );
            }
            if has("providers") {
                issue("providers: only for runtime \"package\" or \"wasm\"");
            }
            if has("maxProtection") {
                issue(
                    "maxProtection: an in-process plugin can read whatever the server can; remove maxProtection",
                );
            }
            if has("settings") {
                issue("settings: not supported for runtime \"in-process\"");
            }
            if has("secrets") {
                issue(
                    "secrets: not supported for runtime \"in-process\" (a provider takes the name of a system vault secret instead)",
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{PLUGIN_RUNTIMES, PluginRuntime, runtime_problems};

    fn package() -> Value {
        json!({
            "name": "echo-plugin", "version": "1.0.0", "apiVersion": "1.0.0",
            "title": "Echo", "description": "Echoes",
            "server": { "command": "node", "args": ["server.mjs"] },
            "tools": { "echo": { "effect": "read", "description": "Echo" } },
            "settings": [{ "key": "region" }], "secrets": ["TOKEN"],
        })
    }

    fn in_process() -> Value {
        json!({
            "name": "auditlog", "version": "1.0.0", "apiVersion": "1.0.0",
            "title": "Audit log", "description": "Hooks every tool call",
            "runtime": "in-process", "entry": "index.mjs",
        })
    }

    fn wasm() -> Value {
        let mut m = package();
        let o = m.as_object_mut().unwrap();
        o.remove("server");
        o.insert("name".into(), json!("echo-wasm"));
        o.insert("runtime".into(), json!("wasm"));
        o.insert("entry".into(), json!("echo.wasm"));
        m
    }

    fn with(mut m: Value, field: &str, v: Value) -> Value {
        let o = m.as_object_mut().unwrap();
        if v.is_null() {
            o.remove(field);
        } else {
            o.insert(field.into(), v);
        }
        m
    }

    fn starts(found: &[String], prefixes: &[&str]) {
        assert_eq!(found.len(), prefixes.len(), "{found:?}");
        for (f, p) in found.iter().zip(prefixes) {
            assert!(f.starts_with(p), "{f} does not start with {p}");
        }
    }

    #[test]
    fn runtimes_match_node_order_and_include_wasm() {
        let names: Vec<_> = PLUGIN_RUNTIMES.iter().map(|r| r.as_str()).collect();
        assert_eq!(names, ["package", "in-process", "wasm"]);
        assert_eq!(PluginRuntime::parse("wasm"), Some(PluginRuntime::Wasm));
        assert_eq!(PluginRuntime::of(&package()), Some(PluginRuntime::Package));
        assert_eq!(PluginRuntime::of(&json!({ "runtime": "deno" })), None);
        starts(
            &runtime_problems(&json!({ "runtime": "deno" })),
            &["Invalid option: expected one of \"package\"|\"in-process\"|\"wasm\""],
        );
    }

    #[test]
    fn package_needs_server_and_tools_and_takes_no_entry() {
        assert!(runtime_problems(&package()).is_empty());
        assert!(runtime_problems(&with(package(), "runtime", json!("package"))).is_empty());
        let bare = with(with(package(), "server", Value::Null), "tools", Value::Null);
        starts(
            &runtime_problems(&bare),
            &["server: required", "tools: required"],
        );
        starts(
            &runtime_problems(&with(package(), "entry", json!("index.mjs"))),
            &["entry: only for runtime \"in-process\" or \"wasm\""],
        );
    }

    #[test]
    fn wasm_needs_wasm_entry_and_tools_and_refuses_server() {
        assert!(runtime_problems(&wasm()).is_empty());
        // The package fields stay allowed: the runtime enforces them.
        let full = with(wasm(), "network", json!(["api.example.com"]));
        assert!(runtime_problems(&with(full, "maxProtection", json!(2))).is_empty());
        assert!(runtime_problems(&with(wasm(), "entry", json!("dist/echo.wasm"))).is_empty());
        starts(
            &runtime_problems(&with(wasm(), "server", json!({ "command": "x" }))),
            &["server: a wasm plugin"],
        );
        starts(
            &runtime_problems(&with(wasm(), "entry", Value::Null)),
            &["entry: required for runtime \"wasm\""],
        );
        starts(
            &runtime_problems(&with(wasm(), "entry", json!("dist/plugin.mjs"))),
            &["entry: for runtime \"wasm\""],
        );
        starts(
            &runtime_problems(&with(wasm(), "tools", Value::Null)),
            &["tools: required"],
        );
    }

    #[test]
    fn in_process_refuses_sandbox_fields_and_wasm_entry() {
        assert!(runtime_problems(&in_process()).is_empty());
        starts(
            &runtime_problems(&with(in_process(), "entry", json!("plugin.wasm"))),
            &["entry: for runtime \"in-process\""],
        );
        starts(
            &runtime_problems(&with(in_process(), "name", json!("audit-log"))),
            &["name: an in-process plugin's name"],
        );
        let mut m = with(in_process(), "entry", Value::Null);
        for (k, v) in [
            ("server", json!({ "command": "node" })),
            ("tools", json!({})),
            ("network", json!(["api.example.com"])),
            ("maxProtection", json!(2)),
            ("settings", json!([])),
            ("secrets", json!([])),
        ] {
            m = with(m, k, v);
        }
        let found = runtime_problems(&m);
        for field in [
            "entry",
            "server",
            "tools",
            "network",
            "maxProtection",
            "settings",
            "secrets",
        ] {
            assert!(
                found.iter().any(|p| p.starts_with(&format!("{field}:"))),
                "{field}: {found:?}"
            );
        }
    }

    #[test]
    fn entry_is_a_relative_code_path_inside_the_package() {
        for entry in [
            "/etc/passwd.js",
            "index.ts",
            "dist/plugin.cjs",
            "../x.js",
            "a/../../x.js",
            "./index.mjs",
            "index.json",
            "octipus-plugin.sig",
            "a\\b.js",
            "",
            "../x.wasm",
        ] {
            let found = runtime_problems(&with(in_process(), "entry", json!(entry)));
            assert!(found.iter().any(|p| p.starts_with("entry:")), "{entry}");
        }
        let long = format!("{}.wasm", "a".repeat(300));
        assert!(
            runtime_problems(&with(wasm(), "entry", json!(long)))
                .iter()
                .any(|p| p.starts_with("Too big: expected string to have <=300"))
        );
    }
}
