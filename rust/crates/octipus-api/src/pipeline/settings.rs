//! The Node settings the request pipeline reads, resolved like
//! `SettingsService.warmCache` (src/config/settings-service.ts): a stored row
//! wins, else the registry's environment variable, else the registry default
//! (src/config/settings-registry.ts).
//!
//! Node holds these values in memory and refreshes them on `settings:changed`
//! NOTIFY; Rust reads the rows per request, which reaches the same value
//! without a listener. ponytail: one indexed query per native request; cache
//! behind a LISTEN once request volume makes it matter.

use octipus_core::config::Env;
use serde_json::Value;
use sqlx::PgPool;

/// A registry entry: key, value type, environment variable, default.
struct Def {
    key: &'static str,
    kind: Kind,
    env: &'static str,
    default: fn() -> Value,
}

#[derive(Clone, Copy)]
enum Kind {
    Number,
    Boolean,
    StringArray,
    String,
}

const DEFS: &[Def] = &[
    Def {
        key: "artifacts.host",
        kind: Kind::String,
        env: "ARTIFACTS_HOST",
        default: || Value::from(""),
    },
    Def {
        key: "modules.enabled",
        kind: Kind::StringArray,
        env: "MODULES_ENABLED",
        default: || Value::Array(vec![]),
    },
    Def {
        key: "multiuser.auditShadow",
        kind: Kind::Boolean,
        env: "MULTIUSER_AUDIT_SHADOW",
        default: || Value::Bool(true),
    },
    Def {
        key: "security.trustedProxies",
        kind: Kind::StringArray,
        env: "TRUSTED_PROXIES",
        default: || Value::Array(vec![]),
    },
    Def {
        key: "api.corsOrigins",
        kind: Kind::StringArray,
        env: "CORS_ORIGINS",
        default: || Value::Array(vec![Value::from("http://localhost:3001")]),
    },
    Def {
        key: "api.rateLimitMax",
        kind: Kind::Number,
        env: "RATE_LIMIT_MAX",
        default: || Value::from(600),
    },
    Def {
        key: "security.sessionMaxAge",
        kind: Kind::Number,
        env: "SESSION_MAX_AGE",
        default: || Value::from(86_400_000),
    },
    Def {
        key: "security.mobileSessionMaxAge",
        kind: Kind::Number,
        env: "MOBILE_SESSION_MAX_AGE",
        default: || Value::from(2_592_000_000_u64),
    },
];

/// The resolved values of one request.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Settings {
    pub artifacts_host: String,
    pub modules_enabled: Vec<String>,
    pub audit_shadow: bool,
    pub trusted_proxies: Vec<String>,
    pub cors_origins: Vec<String>,
    /// JS number; `NaN` when the stored text is not a number.
    pub rate_limit_max: f64,
    pub session_max_age_ms: f64,
    pub mobile_session_max_age_ms: f64,
}

impl Settings {
    /// Read the stored rows of the pipeline's keys and resolve every key.
    pub(crate) async fn load(db: &PgPool, env: &Env) -> Result<Self, sqlx::Error> {
        let keys: Vec<&str> = DEFS.iter().map(|d| d.key).collect();
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT key, value, value_type FROM settings WHERE key = ANY($1)")
                .bind(&keys)
                .fetch_all(db)
                .await?;
        Ok(Self::resolve(&rows, env))
    }

    pub(crate) fn resolve(rows: &[(String, String, String)], env: &Env) -> Self {
        let get = |key: &str| -> Value {
            let Some(def) = DEFS.iter().find(|d| d.key == key) else {
                return Value::Null;
            };
            if let Some((_, raw, value_type)) = rows.iter().find(|(k, _, _)| k == key) {
                return deserialize(raw, value_type);
            }
            match env.get(def.env).filter(|v| !v.is_empty()) {
                Some(v) => from_env(v, def.kind),
                None => (def.default)(),
            }
        };
        Self {
            artifacts_host: js_string(&get("artifacts.host")),
            modules_enabled: strings(&get("modules.enabled")),
            audit_shadow: truthy(&get("multiuser.auditShadow")),
            trusted_proxies: strings(&get("security.trustedProxies")),
            cors_origins: strings(&get("api.corsOrigins")),
            rate_limit_max: number(&get("api.rateLimitMax")),
            session_max_age_ms: number(&get("security.sessionMaxAge")),
            mobile_session_max_age_ms: number(&get("security.mobileSessionMaxAge")),
        }
    }
}

/// `SettingsService.deserialize`.
fn deserialize(raw: &str, value_type: &str) -> Value {
    match value_type {
        "number" => js_number(raw).map_or(Value::Null, Value::from),
        "boolean" => Value::Bool(raw == "true" || raw == "1"),
        "string_array" => match serde_json::from_str::<Value>(raw) {
            Ok(v @ Value::Array(_)) => v,
            _ => Value::Array(
                raw.split(',')
                    .filter(|s| !s.is_empty())
                    .map(Value::from)
                    .collect(),
            ),
        },
        "json" => serde_json::from_str(raw).unwrap_or_else(|_| Value::from(raw)),
        _ => Value::from(raw),
    }
}

/// The environment fallback of `warmCache`.
fn from_env(v: &str, kind: Kind) -> Value {
    match kind {
        Kind::Number => js_number(v).map_or(Value::Null, Value::from),
        Kind::Boolean => Value::Bool(v != "false"),
        Kind::StringArray => Value::Array(
            v.split(',')
                .map(crate::pipeline::js_trim)
                .filter(|s| !s.is_empty())
                .map(Value::from)
                .collect(),
        ),
        Kind::String => Value::from(v),
    }
}

/// JS `Number(text)` for decimal text: trimmed, empty is 0, anything else not
/// a finite decimal is `NaN` (`None`). ponytail: hex/octal/binary literals
/// and `Infinity` are `NaN` here; no Node setting is written that way.
pub(crate) fn js_number(text: &str) -> Option<f64> {
    let t = crate::pipeline::js_trim(text);
    if t.is_empty() {
        return Some(0.0);
    }
    if !t
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return None;
    }
    t.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn number(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// String entries of an array setting; Node's consumers skip or stringify
/// others, and none of these keys stores them.
fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn row(k: &str, v: &str, t: &str) -> (String, String, String) {
        (k.to_owned(), v.to_owned(), t.to_owned())
    }

    #[test]
    fn defaults_apply_without_rows_or_env() {
        let s = Settings::resolve(&[], &Env::new());
        assert_eq!(s.cors_origins, ["http://localhost:3001"]);
        assert!(s.audit_shadow);
        assert!(s.trusted_proxies.is_empty());
        assert!((s.rate_limit_max - 600.0).abs() < f64::EPSILON);
        assert!(s.artifacts_host.is_empty());
    }

    #[test]
    fn row_beats_env_and_env_beats_default() {
        let e = env(&[
            ("TRUSTED_PROXIES", " 10.0.0.1 , ,127.0.0.1"),
            ("MULTIUSER_AUDIT_SHADOW", "false"),
            ("RATE_LIMIT_MAX", ""),
        ]);
        let s = Settings::resolve(&[], &e);
        assert_eq!(s.trusted_proxies, ["10.0.0.1", "127.0.0.1"]);
        assert!(!s.audit_shadow);
        // An empty variable counts as unset.
        assert!((s.rate_limit_max - 600.0).abs() < f64::EPSILON);

        let rows = [
            row("multiuser.auditShadow", "1", "boolean"),
            row("security.trustedProxies", "[\"::1\"]", "string_array"),
        ];
        let s = Settings::resolve(&rows, &e);
        assert!(s.audit_shadow);
        assert_eq!(s.trusted_proxies, ["::1"]);
    }

    #[test]
    fn stored_values_deserialize_like_node() {
        assert_eq!(
            deserialize("a,,b", "string_array"),
            serde_json::json!(["a", "b"])
        );
        assert_eq!(deserialize(" 7 ", "number"), serde_json::json!(7.0));
        assert_eq!(deserialize("x", "number"), Value::Null);
        assert_eq!(deserialize("yes", "boolean"), Value::Bool(false));
        assert_eq!(
            deserialize("{\"a\":1}", "json"),
            serde_json::json!({"a": 1})
        );
        assert_eq!(deserialize("{oops", "json"), Value::from("{oops"));
        let s = Settings::resolve(&[row("api.rateLimitMax", "abc", "number")], &Env::new());
        assert!(s.rate_limit_max.is_nan());
    }

    #[test]
    fn js_number_matches_number_constructor_for_decimals() {
        assert_eq!(js_number(""), Some(0.0));
        assert_eq!(js_number("  12 "), Some(12.0));
        assert_eq!(js_number("1e3"), Some(1000.0));
        assert_eq!(js_number("12px"), None);
        assert_eq!(js_number("1e999"), None);
    }
}
