//! The settings registry of src/config/settings-registry.ts, as captured in
//! `contract/settings-registry.json` (`contract/scripts/settings.ts`), and
//! the value checks of `SettingsService.set` (src/config/settings-service.ts).

use std::sync::OnceLock;

use octipus_core::config::Env;
use octipus_models::js;
use serde::Deserialize;
use serde_json::Value;

const REGISTRY_JSON: &str = include_str!("../../../../contract/settings-registry.json");

/// One `SettingDefinition`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Def {
    pub key: String,
    pub category: String,
    pub value_type: String,
    default_value: Value,
    /// A default under the home directory, relative to it (`homedir()` in Node).
    home_relative_default: Option<String>,
    pub description: String,
    pub is_secret: bool,
    pub vault_name: Option<String>,
    pub env_var: Option<String>,
    pub retired: Option<String>,
    /// `getFieldConstraints(key) ?? undefined`.
    pub constraints: Option<Value>,
    check: Check,
}

/// The boot-schema check of `validateSettingValue`, as far as Rust runs it.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Check {
    /// No schema, or one that accepts every value of the right type.
    Any,
    Plain,
    Number {
        checks: Vec<NumberCheck>,
    },
    Enum {
        values: Vec<String>,
    },
    /// A schema Rust does not reproduce: writes of the key are Node's.
    Node,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "check", rename_all = "snake_case")]
enum NumberCheck {
    Safeint,
    GreaterThan { value: f64, inclusive: bool },
    LessThan { value: f64, inclusive: bool },
}

#[derive(Debug, Deserialize)]
pub(crate) struct Registry {
    /// `getCategories()`: every definition's category, retired ones included.
    pub categories: Vec<String>,
    pub registry: Vec<Def>,
}

/// The parsed registry; `None` (logged) only if the embedded file is broken,
/// in which case every settings request is Node's.
pub(crate) fn registry() -> Option<&'static Registry> {
    static PARSED: OnceLock<Option<Registry>> = OnceLock::new();
    PARSED
        .get_or_init(|| {
            serde_json::from_str(REGISTRY_JSON)
                .map_err(|err| tracing::error!(%err, "settings registry unreadable"))
                .ok()
        })
        .as_ref()
}

impl Registry {
    /// `getSettingDefinition`.
    pub(crate) fn def(&self, key: &str) -> Option<&Def> {
        self.registry.iter().find(|d| d.key == key)
    }

    /// `getSettingsByCategory`: not retired.
    pub(crate) fn by_category<'a>(&'a self, category: &'a str) -> impl Iterator<Item = &'a Def> {
        self.registry
            .iter()
            .filter(move |d| d.category == category && d.retired.is_none())
    }
}

impl Def {
    /// `defaultValue`, the home directory resolved like Node's `homedir()`.
    pub(crate) fn default_value(&self, env: &Env) -> Value {
        match &self.home_relative_default {
            Some(rel) => Value::from(format!(
                "{}/{rel}",
                env.get("HOME").map_or("", String::as_str)
            )),
            None => self.default_value.clone(),
        }
    }

    /// Writes of this key need a check Rust does not run.
    pub(crate) fn node_checked(&self) -> bool {
        matches!(self.check, Check::Node)
    }

    /// The checks `SettingsService.set` runs before it writes: retired, the
    /// value type, then the boot schema (not for secrets). The error is the
    /// text `set` throws. [`NodeChecked`] for a [`Check::Node`] key.
    pub(crate) fn set_error(&self, value: &Value) -> Result<Option<String>, NodeChecked> {
        if let Some(why) = &self.retired {
            return Ok(Some(format!("{} is retired: {why}", self.key)));
        }
        if let Some(err) = type_error(value, &self.value_type) {
            return Ok(Some(err));
        }
        if self.is_secret {
            return Ok(None);
        }
        let issue = match &self.check {
            Check::Node => return Err(NodeChecked),
            Check::Any | Check::Plain => None,
            Check::Enum { values } => value
                .as_str()
                .filter(|v| !values.iter().any(|e| e == v))
                .map(|_| {
                    let list: Vec<String> = values
                        .iter()
                        .map(|v| Value::from(v.as_str()).to_string())
                        .collect();
                    format!("Invalid option: expected one of {}", list.join("|"))
                }),
            Check::Number { checks } => value.as_f64().and_then(|n| number_issue(n, checks)),
        };
        Ok(issue.map(|m| format!("Invalid value for {}: {m}", self.key)))
    }
}

/// The key's boot-schema check is Node's (see [`Def::node_checked`]).
#[derive(Debug)]
pub(crate) struct NodeChecked;

/// `typeof` as JavaScript reports it for a JSON value.
fn type_of(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Null | Value::Array(_) | Value::Object(_) => "object",
    }
}

/// `SettingsService.validateType`.
fn type_error(value: &Value, value_type: &str) -> Option<String> {
    let expect = |want: &str| {
        (type_of(value) != want).then(|| format!("Expected {want}, got {}", type_of(value)))
    };
    match value_type {
        // A JSON number is always finite.
        "number" => expect("number"),
        "boolean" => expect("boolean"),
        "string" => expect("string"),
        "string_array" => (!value
            .as_array()
            .is_some_and(|a| a.iter().all(Value::is_string)))
        .then(|| "Expected array of strings".to_owned()),
        _ => None,
    }
}

/// The first Zod 4 issue of a number schema, checks in schema order.
fn number_issue(n: f64, checks: &[NumberCheck]) -> Option<String> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    checks.iter().find_map(|c| match *c {
        NumberCheck::Safeint if n.fract() != 0.0 => {
            Some("Invalid input: expected int, received number".to_owned())
        }
        NumberCheck::Safeint if n > MAX_SAFE => Some(format!(
            "Too big: expected int to be <={}",
            js::number_to_string(MAX_SAFE)
        )),
        NumberCheck::Safeint if n < -MAX_SAFE => Some(format!(
            "Too small: expected int to be >={}",
            js::number_to_string(-MAX_SAFE)
        )),
        NumberCheck::Safeint => None,
        NumberCheck::GreaterThan { value, inclusive } => {
            (if inclusive { n < value } else { n <= value }).then(|| {
                format!(
                    "Too small: expected number to be >{}{}",
                    if inclusive { "=" } else { "" },
                    js::number_to_string(value)
                )
            })
        }
        NumberCheck::LessThan { value, inclusive } => {
            (if inclusive { n > value } else { n >= value }).then(|| {
                format!(
                    "Too big: expected number to be <{}{}",
                    if inclusive { "=" } else { "" },
                    js::number_to_string(value)
                )
            })
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Probe {
        key: String,
        value: Value,
        error: Option<String>,
    }

    #[test]
    fn registry_parses_with_every_definition() {
        let reg = registry().expect("embedded registry");
        assert_eq!(reg.registry.len(), 225);
        assert!(reg.categories.iter().any(|c| c == "litellm"));
        let root = reg.def("workspace.rootPath").unwrap();
        let env = Env::from_iter([("HOME".to_owned(), "/home/x".to_owned())]);
        assert_eq!(root.default_value(&env), "/home/x/.octipus/workspace");
    }

    /// Every probe Node ran through `set`'s checks gives the same error here,
    /// except keys Rust hands to Node.
    #[test]
    fn set_checks_match_node_probes() {
        let probes: Vec<Probe> = serde_json::from_str(include_str!(
            "../../../../contract/fixtures/settings-validation.json"
        ))
        .unwrap();
        let reg = registry().unwrap();
        let (mut checked, mut handed) = (0, 0);
        for p in &probes {
            let def = reg.def(&p.key).unwrap();
            if let Ok(err) = def.set_error(&p.value) {
                assert_eq!(err, p.error, "{} {}", p.key, p.value);
                checked += 1;
            } else {
                assert!(def.node_checked(), "{}", p.key);
                handed += 1;
            }
        }
        assert!(checked > 5000 && handed > 0, "{checked} {handed}");
    }

    #[test]
    fn type_errors_use_javascript_typeof() {
        assert_eq!(
            type_error(&Value::Null, "number").unwrap(),
            "Expected number, got object"
        );
        assert_eq!(
            type_error(&serde_json::json!([1]), "string_array").unwrap(),
            "Expected array of strings"
        );
        assert!(type_error(&serde_json::json!({}), "json").is_none());
    }
}
