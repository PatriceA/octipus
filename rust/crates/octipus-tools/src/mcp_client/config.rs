//! Server configs as stored: src/shared/mcp-exposure.ts and
//! src/mcp/config-store.ts. A config is the stored JSON object itself, so
//! fields this port does not know survive a save in their place.

use octipus_models::js;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// `MCP_EXPOSURES`.
pub const EXPOSURES: [&str; 4] = ["direct", "deferred", "codemode", "hidden"];
/// `DEFAULT_MCP_EXPOSURE`.
pub const DEFAULT_EXPOSURE: &str = "codemode";

/// A stored server config.
pub type Server = Map<String, Value>;

/// Why an edit or save was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// `MCPConfigConflict`: the stored config moved under the edit (409).
    Conflict(String),
    /// Any other refusal (400 on edit, 500 elsewhere).
    Invalid(String),
}

impl ConfigError {
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Conflict(m) | Self::Invalid(m) => m,
        }
    }
}

/// `isMcpExposure`.
#[must_use]
pub fn is_exposure(v: &Value) -> bool {
    v.as_str().is_some_and(|s| EXPOSURES.contains(&s))
}

/// `patternMatches`: `*` is the regex `.*`, which stops at line terminators.
fn pattern_matches(pattern: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some(('*', rest)) => {
                let mut i = 0;
                loop {
                    if go(rest, &n[i..]) {
                        return true;
                    }
                    match n.get(i) {
                        Some('\n' | '\r' | '\u{2028}' | '\u{2029}') | None => return false,
                        Some(_) => i += 1,
                    }
                }
            }
            Some((c, rest)) => n.first() == Some(c) && go(rest, &n[1..]),
        }
    }
    // ponytail: backtracking matcher, exponential on many `*`; operator-typed patterns are short.
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    go(&p, &n)
}

/// `resolveToolExposure`: the exact override, the first matching `*`
/// pattern, the server's own, else the default.
#[must_use]
pub fn resolve_tool_exposure(server: &Server, tool: &str) -> Value {
    if let Some(overrides) = server.get("toolExposure").and_then(Value::as_object) {
        if let Some(exact) = overrides.get(tool).filter(|v| js::truthy(v)) {
            return exact.clone();
        }
        for (pattern, exposure) in overrides {
            if pattern.contains('*') && pattern_matches(pattern, tool) {
                return exposure.clone();
            }
        }
    }
    match server.get("exposure") {
        None | Some(Value::Null) => Value::from(DEFAULT_EXPOSURE),
        Some(v) => v.clone(),
    }
}

/// `exposureConfigError`; `None` when valid. `None` arguments are absent keys.
#[must_use]
pub fn exposure_config_error(exposure: Option<&Value>, tool: Option<&Value>) -> Option<String> {
    let list = EXPOSURES.join(", ");
    if let Some(e) = exposure.filter(|e| !is_exposure(e)) {
        return Some(format!(
            "exposure must be one of {list}; got {}",
            js::stringify(e)
        ));
    }
    let tool = tool?;
    let Some(map) = tool.as_object() else {
        return Some(
            "toolExposure must be an object mapping tool names or * patterns to an exposure".into(),
        );
    };
    for (key, value) in map {
        if js::trim(key).is_empty() {
            return Some("toolExposure keys must be non-empty tool names or patterns".into());
        }
        if !is_exposure(value) {
            return Some(format!(
                "toolExposure[\"{key}\"] must be one of {list}; got {}",
                js::stringify(value)
            ));
        }
    }
    None
}

/// `configRevision`: sha256 of the config's `JSON.stringify`.
#[must_use]
pub fn config_revision(server: &Server) -> String {
    let text = js::stringify(&Value::Object(server.clone()));
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// `configView`: the config without `env` and `headers` values.
#[must_use]
pub fn config_view(server: &Server) -> Value {
    let mut view = server.clone();
    let env = view.shift_remove("env");
    let headers = view.shift_remove("headers");
    view.insert("revision".into(), Value::from(config_revision(server)));
    let names: Vec<Value> = env
        .as_ref()
        .and_then(Value::as_object)
        .map(|m| m.keys().map(|k| Value::from(k.as_str())).collect())
        .unwrap_or_default();
    view.insert("envNames".into(), Value::Array(names));
    let auth = headers
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|h| h.keys().any(|k| k.to_lowercase() == "authorization"));
    view.insert("hasAuthorization".into(), Value::Bool(auth));
    Value::Object(view)
}

/// The edit's field order (`mcpServerEditSchema`'s shape), as zod returns it.
const EDIT_FIELDS: [&str; 8] = [
    "trustRecoveryHints",
    "name",
    "transport",
    "command",
    "args",
    "cwd",
    "sseUrl",
    "postUrl",
];

/// `mcpServerEditSchema.safeParse` (strict). The parsed edit, `name` trimmed.
#[must_use]
pub fn parse_edit(body: &Value) -> Option<Server> {
    let b = body.as_object()?;
    let str_or_absent = |k: &str| b.get(k).is_none_or(Value::is_string);
    let allowed = |k: &str| {
        k == "revision" || k == "authorization" || k == "envPatch" || EDIT_FIELDS.contains(&k)
    };
    if !b.keys().all(|k| allowed(k)) {
        return None;
    }
    if b.get("revision")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return None;
    }
    let ok = b.get("trustRecoveryHints").is_none_or(Value::is_boolean)
        && b.get("name")
            .is_none_or(|n| n.as_str().is_some_and(|s| !js::trim(s).is_empty()))
        && b.get("transport")
            .is_none_or(|t| matches!(t.as_str(), Some("stdio" | "sse" | "streamable-http")))
        && ["command", "cwd", "sseUrl", "postUrl"]
            .iter()
            .all(|k| str_or_absent(k))
        && b.get("args")
            .is_none_or(|a| a.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
        && b.get("authorization")
            .is_none_or(|a| a.is_string() || a.is_null())
        && b.get("envPatch").is_none_or(|p| {
            p.as_object().is_some_and(|m| {
                m.iter()
                    .all(|(k, v)| !k.is_empty() && (v.is_string() || v.is_null()))
            })
        });
    if !ok {
        return None;
    }
    let mut out = Server::new();
    out.insert("revision".into(), b["revision"].clone());
    for k in EDIT_FIELDS.iter().chain(&["authorization", "envPatch"]) {
        if let Some(v) = b.get(*k) {
            let v = match (*k, v) {
                ("name", Value::String(s)) => Value::from(js::trim(s)),
                _ => v.clone(),
            };
            out.insert((*k).into(), v);
        }
    }
    Some(out)
}

/// `new URL(value)` accepted, with an http(s) scheme.
fn check_url(value: Option<&Value>) -> Result<(), ConfigError> {
    let text = value.and_then(Value::as_str).unwrap_or_default();
    let url = url::Url::parse(text)
        .map_err(|_| ConfigError::Invalid("A valid HTTP URL is required".into()))?;
    if url.scheme() == "http" || url.scheme() == "https" {
        Ok(())
    } else {
        Err(ConfigError::Invalid(
            "Server URLs must use HTTP or HTTPS".into(),
        ))
    }
}

/// `applyServerEdit` with an edit from [`parse_edit`].
///
/// # Errors
/// A stale revision ([`ConfigError::Conflict`]) or an unusable result.
pub fn apply_server_edit(server: &Server, edit: &Server) -> Result<Server, ConfigError> {
    if edit.get("revision").and_then(Value::as_str) != Some(config_revision(server).as_str()) {
        return Err(ConfigError::Conflict(
            "Server changed. Close and reopen the editor to reload its configuration.".into(),
        ));
    }
    let mut next = server.clone();
    for k in EDIT_FIELDS {
        if let Some(v) = edit.get(k) {
            next.insert(k.into(), v.clone());
        }
    }
    if edit.get("cwd").and_then(Value::as_str) == Some("") {
        next.shift_remove("cwd");
    }
    if let Some(auth) = edit.get("authorization") {
        let mut headers: Map<String, Value> = next
            .get("headers")
            .and_then(Value::as_object)
            .map(|h| {
                h.iter()
                    .filter(|(k, _)| k.to_lowercase() != "authorization")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(a) = auth.as_str().map(js::trim).filter(|a| !a.is_empty()) {
            headers.insert("Authorization".into(), Value::from(a));
        }
        next.insert("headers".into(), Value::Object(headers));
    }
    if let Some(patch) = edit.get("envPatch").and_then(Value::as_object) {
        if !next.get("env").is_some_and(Value::is_object) {
            next.insert("env".into(), Value::Object(Map::new()));
        }
        if let Some(Value::Object(env)) = next.get_mut("env") {
            for (k, v) in patch {
                if v.is_null() {
                    env.shift_remove(k);
                } else {
                    env.insert(k.clone(), v.clone());
                }
            }
        }
    }
    match next
        .get("transport")
        .filter(|t| js::truthy(t))
        .and_then(Value::as_str)
    {
        None | Some("stdio") => match next.get("command").and_then(Value::as_str) {
            Some(c) if !js::trim(c).is_empty() => {}
            Some(_) => {
                return Err(ConfigError::Invalid(
                    "A command or executable path is required".into(),
                ));
            }
            None => {
                return Err(ConfigError::Invalid(
                    "Cannot read properties of undefined (reading 'trim')".into(),
                ));
            }
        },
        Some(t) => {
            check_url(next.get("sseUrl"))?;
            if t == "sse" {
                check_url(next.get("postUrl"))?;
            }
        }
    }
    Ok(next)
}

fn id_of(server: &Value) -> String {
    match server.get("id") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => js::stringify(v),
        None => "undefined".into(),
    }
}

fn by_id(list: &[Value]) -> Map<String, Value> {
    let mut m = Map::new();
    for s in list {
        m.insert(id_of(s), s.clone());
    }
    m
}

/// `mergeServerConfigs`: apply only what changed from `before` to `next`
/// onto `current` (storage); a field changed on both sides is a conflict.
///
/// # Errors
/// [`ConfigError::Conflict`] naming the server.
pub fn merge_server_configs(
    before: &[Value],
    next: &[Value],
    current: &[Value],
) -> Result<Vec<Value>, ConfigError> {
    let conflict = |id: &str| {
        ConfigError::Conflict(format!(
            "MCP server '{id}' changed in storage. Reload the server configuration and try again."
        ))
    };
    let mut result = by_id(current);
    let previous = by_id(before);
    let desired = by_id(next);
    for (id, old) in &previous {
        if !desired.contains_key(id) {
            if result.get(id).is_some_and(|stored| stored != old) {
                return Err(conflict(id));
            }
            result.shift_remove(id);
        }
    }
    for (id, server) in &desired {
        let Some(old) = previous.get(id) else {
            if result.get(id).is_some_and(|stored| stored != server) {
                return Err(conflict(id));
            }
            result.insert(id.clone(), server.clone());
            continue;
        };
        let (empty_o, empty_s) = (Map::new(), Map::new());
        let o = old.as_object().unwrap_or(&empty_o);
        let s = server.as_object().unwrap_or(&empty_s);
        let mut fields: Vec<&String> = o.keys().collect();
        fields.extend(s.keys().filter(|k| !o.contains_key(*k)));
        for key in fields {
            if o.get(key) == s.get(key) {
                continue;
            }
            let Some(Value::Object(stored)) = result.get_mut(id) else {
                return Err(conflict(id));
            };
            if stored.get(key) != o.get(key) && stored.get(key) != s.get(key) {
                return Err(conflict(id));
            }
            match s.get(key) {
                None => {
                    stored.shift_remove(key);
                }
                Some(v) => {
                    stored.insert(key.clone(), v.clone());
                }
            }
        }
    }
    Ok(result.into_iter().map(|(_, v)| v).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[allow(clippy::needless_pass_by_value)]
    fn obj(v: Value) -> Server {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn exposure_resolution_and_errors() {
        let s =
            obj(json!({"exposure": "direct", "toolExposure": {"a*": "hidden", "ab": "deferred"}}));
        assert_eq!(resolve_tool_exposure(&s, "ab"), json!("deferred"));
        assert_eq!(resolve_tool_exposure(&s, "abc"), json!("hidden"));
        assert_eq!(resolve_tool_exposure(&s, "a\nb"), json!("direct"));
        assert_eq!(
            resolve_tool_exposure(&Server::new(), "x"),
            json!("codemode")
        );
        assert_eq!(
            exposure_config_error(Some(&json!("nope")), None).as_deref(),
            Some("exposure must be one of direct, deferred, codemode, hidden; got \"nope\"")
        );
        assert_eq!(
            exposure_config_error(None, Some(&json!({" ": "direct"}))).as_deref(),
            Some("toolExposure keys must be non-empty tool names or patterns")
        );
        assert!(
            exposure_config_error(Some(&json!("hidden")), Some(&json!({"x": "direct"}))).is_none()
        );
    }

    #[test]
    fn edit_applies_auth_env_and_checks_urls() {
        let s = obj(
            json!({"id": "a", "name": "A", "command": "x", "env": {"K": "1", "L": "2"}, "headers": {"authorization": "old", "X": "y"}, "cwd": "/w", "isEnabled": true}),
        );
        let rev = config_revision(&s);
        let edit = parse_edit(&json!({"revision": rev, "name": " B ", "cwd": "", "authorization": " tok ", "envPatch": {"K": null, "M": "3"}})).unwrap();
        let next = apply_server_edit(&s, &edit).unwrap();
        assert_eq!(
            Value::Object(next),
            json!({"id": "a", "name": "B", "command": "x", "env": {"L": "2", "M": "3"}, "headers": {"X": "y", "Authorization": "tok"}, "isEnabled": true})
        );
        assert!(matches!(
            apply_server_edit(&s, &obj(json!({"revision": "x"}))),
            Err(ConfigError::Conflict(_))
        ));
        let bad = parse_edit(&json!({"revision": rev, "transport": "sse", "sseUrl": "http://h/s", "postUrl": "ftp://h"})).unwrap();
        assert_eq!(
            apply_server_edit(&s, &bad),
            Err(ConfigError::Invalid(
                "Server URLs must use HTTP or HTTPS".into()
            ))
        );
        assert!(parse_edit(&json!({"revision": rev, "extra": 1})).is_none());
        let view = config_view(&s);
        assert_eq!(view["envNames"], json!(["K", "L"]));
        assert_eq!(view["hasAuthorization"], json!(true));
        assert!(view.get("env").is_none());
    }

    #[test]
    fn merge_keeps_external_edits_and_refuses_conflicts() {
        let before = vec![json!({"id": "a", "name": "A", "isEnabled": true})];
        let next = vec![
            json!({"id": "a", "name": "A", "isEnabled": false}),
            json!({"id": "b", "name": "B"}),
        ];
        let current = vec![
            json!({"id": "a", "name": "A2", "isEnabled": true}),
            json!({"id": "c"}),
        ];
        assert_eq!(
            merge_server_configs(&before, &next, &current).unwrap(),
            vec![
                json!({"id": "a", "name": "A2", "isEnabled": false}),
                json!({"id": "c"}),
                json!({"id": "b", "name": "B"})
            ]
        );
        let clash = vec![json!({"id": "a", "name": "A", "isEnabled": "x"})];
        assert_eq!(
            merge_server_configs(&before, &next, &clash)
                .unwrap_err()
                .message(),
            "MCP server 'a' changed in storage. Reload the server configuration and try again."
        );
    }
}
