//! What a package asks for, in words, and what changed between two versions
//! (`shared/plugin-permissions.ts`, `permissionsGuidance` of
//! `shared/plugin-declarations.ts`). Read from a `PluginPermissionsSummary`.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Value, json};

use super::str_of;
use crate::declarations::{
    IN_PROCESS_NOTE, MODEL_CLI_TOOLS_WARNING, egress_read_warning, host_scope_words,
};
use crate::manifest::format_store_bytes;

fn arr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn strs(v: &Value, k: &str) -> Vec<String> {
    arr(v, k)
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn num(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

fn quota(v: &Value) -> Option<u64> {
    v.get("store")
        .and_then(|s| s.get("quotaBytes"))
        .and_then(Value::as_u64)
}

/// `permissionsGuidance`.
#[must_use]
pub fn permissions_guidance(p: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if str_of(p, "runtime") == "in-process" {
        out.push(json!({ "code": "in_process", "message": IN_PROCESS_NOTE }));
    }
    if let Some(m) = egress_read_warning(&strs(p, "host"), !arr(p, "pages").is_empty()) {
        out.push(json!({ "code": "egress_with_read", "message": m }));
    }
    if p.get("trustedInput") == Some(&Value::Bool(true)) {
        out.push(json!({ "code": "model_cli_tools", "message": format!("It declares model.trustedInput: {MODEL_CLI_TOOLS_WARNING}") }));
    }
    out
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn roles_given(v: &Value) -> bool {
    v.get("roles").is_some_and(|r| !r.is_null())
}

/// `permissionsAskSummary`.
#[must_use]
#[allow(clippy::too_many_lines)] // Node's lines, in Node's order
pub fn ask_summary(p: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if str_of(p, "runtime") == "in-process" {
        out.push("Runs inside the Octipus server process, with its full authority".into());
    }
    for scope in strs(p, "host") {
        out.push(
            host_scope_words(&scope)
                .map_or_else(|| format!("Host API scope {scope}"), str::to_owned),
        );
    }
    let network = strs(p, "network");
    out.push(if network.is_empty() {
        "No network access".into()
    } else {
        format!("Connects to {}", network.join(", "))
    });
    let secrets = strs(p, "secrets");
    if !secrets.is_empty() {
        out.push(format!(
            "Asks you for these secrets: {}",
            secrets.join(", ")
        ));
    }
    let settings = strs(p, "settings");
    if !settings.is_empty() {
        out.push(format!("Settings: {}", settings.join(", ")));
    }
    if let Some(q) = quota(p) {
        out.push(format!(
            "Keeps up to {} of its own data per user",
            format_store_bytes(q)
        ));
    }
    let e = p.get("effects").cloned().unwrap_or(Value::Null);
    let tools: Vec<String> = [
        ("read", "read tool", "read tools"),
        ("write", "write tool", "write tools"),
        ("external", "external tool", "external tools"),
    ]
    .iter()
    .filter(|(k, ..)| num(&e, k) > 0)
    .map(|(k, one, many)| plural(num(&e, k), one, many))
    .collect();
    out.push(if tools.is_empty() {
        "No tools".into()
    } else {
        format!("Tools: {}", tools.join(", "))
    });
    let c = p.get("contributions").cloned().unwrap_or(Value::Null);
    let cmds = arr(&c, "commands");
    if !cmds.is_empty() {
        out.push(format!(
            "Adds slash commands: {}",
            cmds.iter()
                .map(|x| format!("/{}", str_of(x, "name")))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let sch = arr(&c, "schedules");
    if !sch.is_empty() {
        out.push(format!(
            "Runs on a schedule: {}",
            sch.iter()
                .map(|x| format!("{} ({} UTC)", str_of(x, "id"), str_of(x, "cron")))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let ev = arr(&c, "events");
    if !ev.is_empty() {
        out.push(format!(
            "Reacts to events: {}",
            super::dedup(ev.iter().map(|x| str_of(x, "on").to_owned())).join(", ")
        ));
    }
    if let Some(pr) = c.get("prompt").filter(|v| !v.is_null()) {
        out.push(format!(
            "Adds text to {}",
            if roles_given(pr) {
                "some agents' instructions"
            } else {
                "every agent's instructions"
            }
        ));
    }
    if let Some(cx) = c.get("context").filter(|v| !v.is_null()) {
        out.push(format!(
            "Adds context to {}",
            if roles_given(cx) {
                "some agents' turns"
            } else {
                "every agent turn"
            }
        ));
    }
    let pages = arr(p, "pages");
    if !pages.is_empty() {
        out.push(format!(
            "Adds {}: {}",
            plural(pages.len() as u64, "page", "pages"),
            pages
                .iter()
                .map(|x| str_of(x, "title"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let dash = arr(p, "dashboards");
    if !dash.is_empty() {
        out.push(format!(
            "Adds {}: {}",
            plural(dash.len() as u64, "dashboard", "dashboards"),
            dash.iter()
                .map(|x| str_of(x, "title"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for c in arr(p, "companions") {
        out.push(format!(
            "Includes {}companion service: {} (manual installation on {})",
            if c.get("optional") == Some(&Value::Bool(true)) {
                "optional "
            } else {
                ""
            },
            str_of(c, "title"),
            c.get("runsOn").map_or_else(String::new, |v| v
                .as_str()
                .map_or_else(|| v.to_string(), str::to_owned))
        ));
    }
    for provider in arr(p, "providers") {
        out.push(format!(
            "Provides AI models: {} (conversations sent to them go to the plugin and on to its hosts)",
            crate::declarations::provider_models(str_of(p, "name"), provider)
        ));
    }
    if p.get("trustedInput") == Some(&Value::Bool(true)) {
        out.push("Asks to run its model calls on CLI lanes (needs a separate approval)".into());
    }
    out.push(format!(
        "Sees data up to protection level {}",
        p.get("maxProtection")
            .map_or_else(String::new, ToString::to_string)
    ));
    out
}

fn rank(e: &str) -> u8 {
    match e {
        "write" => 1,
        "external" => 2,
        _ => 0,
    }
}

/// `effectChangeWidens`.
#[must_use]
pub fn effect_change_widens(from: &str, to: &str) -> bool {
    rank(to) > rank(from) || (to == "read" && from != "read")
}

struct Diff(Vec<Value>);

impl Diff {
    fn add(&mut self, kind: &str, change: &str, text: String, widens: bool) {
        self.0
            .push(json!({ "kind": kind, "change": change, "text": Value::String(text), "widens": widens }));
    }
}

/// `JSON.stringify(v ?? null)`.
fn js(v: Option<&Value>) -> String {
    v.unwrap_or(&Value::Null).to_string()
}

fn roles_text(v: &Value) -> String {
    match v.get("roles").and_then(Value::as_array) {
        Some(r) => format!(
            "roles {}",
            r.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => "every role".into(),
    }
}

fn reaches_more(before: &Value, after: &Value) -> bool {
    let b = before.get("roles").and_then(Value::as_array);
    let a = after.get("roles").and_then(Value::as_array);
    b.is_some_and(|b| a.is_none_or(|a| a.iter().any(|r| !b.contains(r))))
}

fn by<'a>(list: &'a [Value], key: &str) -> BTreeMap<String, &'a Value> {
    list.iter()
        .map(|x| (str_of(x, key).to_owned(), x))
        .collect()
}

fn ordered<'a>(list: &'a [Value], key: &str) -> Vec<(String, &'a Value)> {
    list.iter()
        .map(|x| (str_of(x, key).to_owned(), x))
        .collect()
}

/// `diffPermissions(before, after)`: `{ widened, changes }`.
#[must_use]
#[allow(clippy::too_many_lines)] // Node's rules, in Node's order
pub fn diff_permissions(before: &Value, after: &Value) -> Value {
    let mut d = Diff(Vec::new());
    let (br, ar) = (str_of(before, "runtime"), str_of(after, "runtime"));
    if br != ar {
        d.add(
            "runtime",
            "changed",
            format!("runtime {br} → {ar}"),
            ar == "in-process",
        );
    }
    let (ba, aa) = (str_of(before, "apiVersion"), str_of(after, "apiVersion"));
    if ba != aa {
        d.add(
            "apiVersion",
            "changed",
            format!("apiVersion {ba} → {aa}"),
            false,
        );
    }
    for (kind, label, widens) in [
        ("host", "host API scope", true),
        ("network", "network host", true),
        ("secrets", "secret", true),
        ("settings", "setting", false),
    ] {
        let (was, now) = (strs(before, kind), strs(after, kind));
        for v in now.iter().filter(|v| !was.contains(v)) {
            d.add(kind, "added", format!("{label} {v}"), widens);
        }
        for v in was.iter().filter(|v| !now.contains(v)) {
            d.add(kind, "removed", format!("{label} {v}"), false);
        }
    }
    match (quota(before), quota(after)) {
        (None, Some(n)) => d.add(
            "store",
            "added",
            format!("store ({} per user)", format_store_bytes(n)),
            true,
        ),
        (Some(w), None) => d.add(
            "store",
            "removed",
            format!("store ({} per user)", format_store_bytes(w)),
            false,
        ),
        (Some(w), Some(n)) if w != n => d.add(
            "store",
            if n > w { "wider" } else { "narrower" },
            format!(
                "store quota {} → {} per user",
                format_store_bytes(w),
                format_store_bytes(n)
            ),
            n > w,
        ),
        _ => {}
    }
    let was = by(arr(before, "tools"), "name");
    for (name, t) in ordered(arr(after, "tools"), "name") {
        let effect = str_of(t, "effect");
        match was.get(&name).map(|o| str_of(o, "effect")) {
            None => d.add("tool", "added", format!("tool {name} ({effect})"), true),
            Some(old) if old != effect => {
                let wider = effect_change_widens(old, effect);
                let text = if effect == "read" {
                    format!(
                        "tool {name}: {old} → read (no longer asked before each call; may run unattended)"
                    )
                } else {
                    format!("tool {name}: {old} → {effect}")
                };
                d.add(
                    "tool",
                    if wider { "wider" } else { "narrower" },
                    text,
                    wider,
                );
            }
            _ => {}
        }
    }
    let now = by(arr(after, "tools"), "name");
    for (name, t) in ordered(arr(before, "tools"), "name") {
        if !now.contains_key(&name) {
            d.add(
                "tool",
                "removed",
                format!("tool {name} ({})", str_of(t, "effect")),
                false,
            );
        }
    }
    diff_contributions(before, after, &mut d);
    let oc = by(arr(before, "companions"), "id");
    let nc = by(arr(after, "companions"), "id");
    for (id, c) in ordered(arr(after, "companions"), "id") {
        match oc.get(&id) {
            None => d.add(
                "companions",
                "added",
                format!("companion service {id} (manual installation)"),
                true,
            ),
            Some(o) if **o != *c => d.add(
                "companions",
                "changed",
                format!("companion service {id} metadata or bundle path"),
                true,
            ),
            _ => {}
        }
    }
    for (id, _) in ordered(arr(before, "companions"), "id") {
        if !nc.contains_key(&id) {
            d.add(
                "companions",
                "removed",
                format!("companion service {id}"),
                false,
            );
        }
    }
    let (op, np) = (
        by(arr(before, "providers"), "id"),
        by(arr(after, "providers"), "id"),
    );
    for (id, p) in ordered(arr(after, "providers"), "id") {
        let was = op.get(&id).map(|o| strs(o, "models")).unwrap_or_default();
        for model in strs(p, "models").iter().filter(|m| !was.contains(m)) {
            d.add(
                "providers",
                "added",
                format!("AI model {model} of provider {id}"),
                true,
            );
        }
        if let Some(o) = op.get(&id)
            && str_of(o, "tool") != str_of(p, "tool")
        {
            d.add(
                "providers",
                "changed",
                format!(
                    "provider {id}: tool {} → {}",
                    str_of(o, "tool"),
                    str_of(p, "tool")
                ),
                true,
            );
        }
    }
    for (id, o) in ordered(arr(before, "providers"), "id") {
        let now = np.get(&id).map(|p| strs(p, "models")).unwrap_or_default();
        for model in strs(o, "models").iter().filter(|m| !now.contains(m)) {
            d.add(
                "providers",
                "removed",
                format!("AI model {model} of provider {id}"),
                false,
            );
        }
    }
    let ti = |v: &Value| v.get("trustedInput") == Some(&Value::Bool(true));
    if !ti(before) && ti(after) {
        d.add("trustedInput", "added", "model.trustedInput".into(), true);
    }
    if ti(before) && !ti(after) {
        d.add(
            "trustedInput",
            "removed",
            "model.trustedInput".into(),
            false,
        );
    }
    let (bm, am) = (num(before, "maxProtection"), num(after, "maxProtection"));
    if bm != am {
        d.add(
            "maxProtection",
            if am > bm { "wider" } else { "narrower" },
            format!("maxProtection {bm} → {am}"),
            am > bm,
        );
    }
    let widened = d.0.iter().any(|c| c["widens"] == Value::Bool(true));
    json!({ "widened": widened, "changes": d.0 })
}

#[allow(clippy::too_many_lines)] // Node's rules, in Node's order
fn diff_contributions(before: &Value, after: &Value, d: &mut Diff) {
    let null = Value::Null;
    let b = before.get("contributions").unwrap_or(&null);
    let a = after.get("contributions").unwrap_or(&null);
    let was = by(arr(b, "commands"), "name");
    for (name, c) in ordered(arr(a, "commands"), "name") {
        let tool = str_of(c, "tool");
        match was.get(&name) {
            None => d.add(
                "contribution",
                "added",
                format!("command /{name} → {tool}"),
                true,
            ),
            Some(old) => {
                if str_of(old, "tool") != tool {
                    d.add(
                        "contribution",
                        "changed",
                        format!("command /{name}: {} → {tool}", str_of(old, "tool")),
                        true,
                    );
                }
                if js(old.get("input")) != js(c.get("input")) {
                    d.add(
                        "contribution",
                        "changed",
                        format!(
                            "command /{name}: input {} → {}",
                            js(old.get("input")),
                            js(c.get("input"))
                        ),
                        false,
                    );
                }
            }
        }
    }
    let now = by(arr(a, "commands"), "name");
    for (name, c) in ordered(arr(b, "commands"), "name") {
        if !now.contains_key(&name) {
            d.add(
                "contribution",
                "removed",
                format!("command /{name} → {}", str_of(c, "tool")),
                false,
            );
        }
    }
    let was = by(arr(b, "schedules"), "id");
    for (id, x) in ordered(arr(a, "schedules"), "id") {
        let Some(old) = was.get(&id) else {
            d.add(
                "contribution",
                "added",
                format!(
                    "schedule {id} ({} UTC) → {}",
                    str_of(x, "cron"),
                    str_of(x, "tool")
                ),
                true,
            );
            continue;
        };
        if str_of(old, "tool") != str_of(x, "tool") {
            d.add(
                "contribution",
                "changed",
                format!(
                    "schedule {id}: tool {} → {}",
                    str_of(old, "tool"),
                    str_of(x, "tool")
                ),
                true,
            );
        }
        if str_of(old, "cron") != str_of(x, "cron") {
            d.add(
                "contribution",
                "changed",
                format!(
                    "schedule {id}: cron {} → {} (UTC)",
                    str_of(old, "cron"),
                    str_of(x, "cron")
                ),
                true,
            );
        }
        if js(old.get("input")) != js(x.get("input")) {
            d.add(
                "contribution",
                "changed",
                format!(
                    "schedule {id}: input {} → {}",
                    js(old.get("input")),
                    js(x.get("input"))
                ),
                false,
            );
        }
    }
    let now = by(arr(a, "schedules"), "id");
    for (id, x) in ordered(arr(b, "schedules"), "id") {
        if !now.contains_key(&id) {
            d.add(
                "contribution",
                "removed",
                format!(
                    "schedule {id} ({} UTC) → {}",
                    str_of(x, "cron"),
                    str_of(x, "tool")
                ),
                false,
            );
        }
    }
    let key = |e: &Value| format!("{} → {}", str_of(e, "on"), str_of(e, "tool"));
    let we: Vec<String> = super::dedup(arr(b, "events").iter().map(key));
    let ne: Vec<String> = super::dedup(arr(a, "events").iter().map(key));
    for e in ne.iter().filter(|e| !we.contains(e)) {
        d.add("contribution", "added", format!("event {e}"), true);
    }
    for e in we.iter().filter(|e| !ne.contains(e)) {
        d.add("contribution", "removed", format!("event {e}"), false);
    }
    let some = |v: Option<&Value>| v.filter(|x| !x.is_null()).cloned();
    match (some(b.get("prompt")), some(a.get("prompt"))) {
        (None, Some(ap)) => d.add(
            "contribution",
            "added",
            format!("prompt {} ({})", str_of(&ap, "file"), roles_text(&ap)),
            true,
        ),
        (Some(bp), None) => d.add(
            "contribution",
            "removed",
            format!("prompt {}", str_of(&bp, "file")),
            false,
        ),
        (Some(bp), Some(ap)) => {
            if str_of(&bp, "file") != str_of(&ap, "file") || bp.get("sha256") != ap.get("sha256") {
                d.add(
                    "contribution",
                    "changed",
                    format!("prompt text ({})", str_of(&ap, "file")),
                    true,
                );
            }
            if js(bp.get("roles")) != js(ap.get("roles")) {
                d.add(
                    "contribution",
                    "changed",
                    format!("prompt {} → {}", roles_text(&bp), roles_text(&ap)),
                    reaches_more(&bp, &ap),
                );
            }
        }
        (None, None) => {}
    }
    let wr = by(arr(b, "roles"), "id");
    for (id, r) in ordered(arr(a, "roles"), "id") {
        match wr.get(&id) {
            None => d.add(
                "contribution",
                "added",
                format!(
                    "role {id} ({}; tools {})",
                    str_of(r, "lane"),
                    strs(r, "tools").join(", ")
                ),
                true,
            ),
            Some(old) if **old != *r => {
                let old_tools = strs(old, "tools");
                let new_tools: Vec<String> = strs(r, "tools")
                    .into_iter()
                    .filter(|t| !old_tools.contains(t))
                    .collect();
                let mut keys: Vec<String> = old
                    .as_object()
                    .into_iter()
                    .flat_map(|o| o.keys().cloned())
                    .collect();
                for k in r.as_object().into_iter().flat_map(|o| o.keys()) {
                    if !keys.contains(k) {
                        keys.push(k.clone());
                    }
                }
                let fields: Vec<String> = keys
                    .iter()
                    .filter(|k| *k != "id" && js(old.get(k.as_str())) != js(r.get(k.as_str())))
                    .map(|k| match k.as_str() {
                        "promptSha256" => "prompt text".into(),
                        "tools" if !new_tools.is_empty() => {
                            format!("tools (adds {})", new_tools.join(", "))
                        }
                        other => other.to_owned(),
                    })
                    .collect();
                d.add(
                    "contribution",
                    "changed",
                    format!("role {id}: {} changed", fields.join(", ")),
                    true,
                );
            }
            _ => {}
        }
    }
    let nr = by(arr(a, "roles"), "id");
    for (id, _) in ordered(arr(b, "roles"), "id") {
        if !nr.contains_key(&id) {
            d.add("contribution", "removed", format!("role {id}"), false);
        }
    }
    match (some(b.get("context")), some(a.get("context"))) {
        (None, Some(ac)) => d.add(
            "contribution",
            "added",
            format!("context → {} ({})", str_of(&ac, "tool"), roles_text(&ac)),
            true,
        ),
        (Some(bc), None) => d.add(
            "contribution",
            "removed",
            format!("context → {}", str_of(&bc, "tool")),
            false,
        ),
        (Some(bc), Some(ac)) => {
            if str_of(&bc, "tool") != str_of(&ac, "tool") {
                d.add(
                    "contribution",
                    "changed",
                    format!(
                        "context tool {} → {}",
                        str_of(&bc, "tool"),
                        str_of(&ac, "tool")
                    ),
                    true,
                );
            }
            if js(bc.get("roles")) != js(ac.get("roles")) {
                d.add(
                    "contribution",
                    "changed",
                    format!("context {} → {}", roles_text(&bc), roles_text(&ac)),
                    reaches_more(&bc, &ac),
                );
            }
        }
        (None, None) => {}
    }
    let wp = by(arr(before, "pages"), "path");
    for (path, p) in ordered(arr(after, "pages"), "path") {
        match wp.get(&path) {
            None => d.add(
                "pages",
                "added",
                format!("page {path} (\"{}\")", str_of(p, "title")),
                true,
            ),
            Some(o)
                if str_of(o, "title") != str_of(p, "title")
                    || str_of(o, "entry") != str_of(p, "entry") =>
            {
                d.add(
                    "pages",
                    "changed",
                    format!(
                        "page {path}: \"{}\" {} → \"{}\" {}",
                        str_of(o, "title"),
                        str_of(o, "entry"),
                        str_of(p, "title"),
                        str_of(p, "entry")
                    ),
                    true,
                );
            }
            _ => {}
        }
    }
    let np = by(arr(after, "pages"), "path");
    for (path, p) in ordered(arr(before, "pages"), "path") {
        if !np.contains_key(&path) {
            d.add(
                "pages",
                "removed",
                format!("page {path} (\"{}\")", str_of(p, "title")),
                false,
            );
        }
    }
    if let (Some(bu), Some(au)) = (some(before.get("ui")), some(after.get("ui")))
        && (str_of(&bu, "dir") != str_of(&au, "dir") || bu.get("sha256") != au.get("sha256"))
    {
        d.add(
            "pages",
            "changed",
            format!("page files ({}/)", str_of(&au, "dir")),
            true,
        );
    }
    let wd = by(arr(before, "dashboards"), "id");
    for (id, dash) in ordered(arr(after, "dashboards"), "id") {
        let Some(old) = wd.get(&id) else {
            d.add(
                "dashboards",
                "added",
                format!(
                    "dashboard {id} (\"{}\"): {}",
                    str_of(dash, "title"),
                    arr(dash, "widgets")
                        .iter()
                        .map(|w| str_of(w, "tool"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                true,
            );
            continue;
        };
        let ow = by(arr(old, "widgets"), "id");
        for w in arr(dash, "widgets") {
            let wid = str_of(w, "id");
            match ow.get(wid) {
                None => d.add(
                    "dashboards",
                    "added",
                    format!("dashboard {id}: widget {wid} → {}", str_of(w, "tool")),
                    true,
                ),
                Some(o)
                    if str_of(o, "tool") != str_of(w, "tool")
                        || js(o.get("input")) != js(w.get("input")) =>
                {
                    d.add(
                        "dashboards",
                        "changed",
                        format!(
                            "dashboard {id}: widget {wid} {} {} → {} {}",
                            str_of(o, "tool"),
                            js(o.get("input")),
                            str_of(w, "tool"),
                            js(w.get("input"))
                        ),
                        true,
                    );
                }
                Some(o)
                    if str_of(o, "type") != str_of(w, "type")
                        || str_of(o, "title") != str_of(w, "title") =>
                {
                    d.add(
                        "dashboards",
                        "changed",
                        format!(
                            "dashboard {id}: widget {wid} (\"{}\", {})",
                            str_of(w, "title"),
                            str_of(w, "type")
                        ),
                        false,
                    );
                }
                _ => {}
            }
        }
        let now_ids: HashSet<&str> = arr(dash, "widgets")
            .iter()
            .map(|w| str_of(w, "id"))
            .collect();
        for w in arr(old, "widgets") {
            if !now_ids.contains(str_of(w, "id")) {
                d.add(
                    "dashboards",
                    "removed",
                    format!(
                        "dashboard {id}: widget {} → {}",
                        str_of(w, "id"),
                        str_of(w, "tool")
                    ),
                    false,
                );
            }
        }
        if str_of(old, "title") != str_of(dash, "title") {
            d.add(
                "dashboards",
                "changed",
                format!(
                    "dashboard {id}: \"{}\" → \"{}\"",
                    str_of(old, "title"),
                    str_of(dash, "title")
                ),
                false,
            );
        }
    }
    let nd = by(arr(after, "dashboards"), "id");
    for (id, dash) in ordered(arr(before, "dashboards"), "id") {
        if !nd.contains_key(&id) {
            d.add(
                "dashboards",
                "removed",
                format!("dashboard {id} (\"{}\")", str_of(dash, "title")),
                false,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(host: &[&str], tools: &Value) -> Value {
        json!({
            "runtime": "package", "apiVersion": "1.0.0", "host": host, "network": [], "secrets": [], "settings": [],
            "store": null, "tools": tools.clone(), "effects": { "read": 1, "write": 0, "external": 0 },
            "contributions": { "commands": [], "schedules": [], "events": [], "prompt": null, "context": null },
            "pages": [], "ui": null, "trustedInput": false, "maxProtection": 4,
        })
    }

    #[test]
    fn diff_marks_what_widens() {
        let before = p(
            &["notes:read"],
            &json!([{ "name": "a", "effect": "write" }, { "name": "gone", "effect": "read" }]),
        );
        let after = p(
            &["notes:read", "web:read"],
            &json!([{ "name": "a", "effect": "read" }]),
        );
        let d = diff_permissions(&before, &after);
        assert_eq!(d["widened"], true);
        let texts: Vec<&str> = d["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            texts,
            vec![
                "host API scope web:read",
                "tool a: write → read (no longer asked before each call; may run unattended)",
                "tool gone (read)",
            ]
        );
        assert_eq!(diff_permissions(&before, &before)["changes"], json!([]));
        assert!(effect_change_widens("read", "external"));
        assert!(!effect_change_widens("external", "write"));
    }

    #[test]
    fn summary_and_guidance() {
        let s = ask_summary(&p(
            &["notes:read", "web:read"],
            &json!([{ "name": "a", "effect": "read" }]),
        ));
        assert_eq!(s[0], "Reads your notes");
        assert!(s.contains(&"No network access".to_owned()));
        assert!(s.contains(&"Tools: 1 read tool".to_owned()));
        assert_eq!(s.last().unwrap(), "Sees data up to protection level 4");
        let g = permissions_guidance(&p(&["notes:read", "web:read"], &json!([])));
        assert_eq!(g[0]["code"], "egress_with_read");
    }
}
