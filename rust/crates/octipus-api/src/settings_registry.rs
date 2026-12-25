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

    /// The checks `SettingsService.set` runs before it writes: retired, the
    /// value type, then the boot schema (not for secrets). The error is the
    /// text `set` throws. [`NodeChecked`] when the key's boot schema is one Rust
    /// does not reproduce for this value.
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
            Check::Node => ported_issue(&self.key, value)?,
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

/// The first issue of a [`Check::Node`] key's boot schema that Rust
/// reproduces by hand (src/config/schema.ts); [`NodeChecked`] otherwise.
/// The value already passed [`type_error`] (`string_array`).
fn ported_issue(key: &str, value: &Value) -> Result<Option<String>, NodeChecked> {
    if let Some(parsed) = crate::host_schema::boot_schema(key, value) {
        return Ok(parsed
            .err()
            .and_then(|issues| crate::host_schema::messages(&issues).into_iter().next()));
    }
    let entries = || {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    };
    let first =
        |ok: fn(&str) -> bool, message: &str| entries().any(|e| !ok(e)).then(|| message.to_owned());
    match key {
        "security.trustedProxies" => Ok(first(
            is_address_or_cidr,
            "must be an IP address or CIDR range (e.g. 127.0.0.1, 10.0.0.0/8, fd00::/8)",
        )),
        "federation.lanCidrs" => Ok(first(
            is_address_or_cidr,
            "must be an IP address or a CIDR range (e.g. 192.168.1.0/24)",
        )),
        "plugins.revokedKeys" => Ok(first(is_key_id, "a key id, ed25519:<64 hex>")),
        _ => Err(NodeChecked),
    }
}

/// `/^ed25519:[0-9a-f]{64}$/`.
fn is_key_id(s: &str) -> bool {
    s.strip_prefix("ed25519:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// `isAddressOrCidr` (src/config/schema.ts) with `net.isIP`.
fn is_address_or_cidr(entry: &str) -> bool {
    // `String.prototype.trim`: ECMAScript white space and line terminators.
    let js_space = |c: char| {
        matches!(
            c,
            '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                ..='\u{200a}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{205f}'
                    | '\u{3000}'
                    | '\u{feff}'
        )
    };
    let mut parts = entry.trim_matches(js_space).split('/');
    let (address, prefix) = (parts.next().unwrap_or_default(), parts.next());
    if parts.next().is_some() {
        return false;
    }
    // `/^::ffff:(?=\d)/i`
    let unmapped = match address.get(..7) {
        Some(head)
            if head.eq_ignore_ascii_case("::ffff:")
                && address[7..].starts_with(|c: char| c.is_ascii_digit()) =>
        {
            &address[7..]
        }
        _ => address,
    };
    let max = match unmapped.split_once('%') {
        // `isIP`'s IPv6 zone: `%` and `[0-9a-zA-Z-.:]+`.
        Some((ip, zone)) => {
            let zoned = !zone.is_empty()
                && zone
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-.:".contains(&b));
            if !zoned || ip.parse::<std::net::Ipv6Addr>().is_err() {
                return false;
            }
            128.0
        }
        None => match unmapped.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(_)) => 32.0,
            Ok(std::net::IpAddr::V6(_)) => 128.0,
            Err(_) => return false,
        },
    };
    let Some(prefix) = prefix else { return true };
    // `Number(prefix) - shift`, `/^\d+$/`, then the family's range.
    let shift = if unmapped.len() == address.len() {
        0.0
    } else {
        96.0
    };
    let bits = prefix.parse::<f64>().unwrap_or(f64::NAN) - shift;
    !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit()) && (0.0..=max).contains(&bits)
}

/// The key's boot-schema check is Node's (see [`Def::set_error`]).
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
        assert_eq!(reg.registry.len(), 230);
        assert!(reg.categories.iter().any(|c| c == "litellm"));
        let root = reg.def("workspace.rootPath").unwrap();
        let env = Env::from_iter([("HOME".to_owned(), "/home/x".to_owned())]);
        assert_eq!(root.default_value(&env), "/home/x/.octipus/workspace");
    }

    /// Every probe Node ran through `set`'s checks gives the same error here,
    /// except the key the route refuses before `set`.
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
                // The route refuses this key before `set` (Settings → Environments).
                assert_eq!(p.key, "security.executionEnvironments");
                handed += 1;
            }
        }
        assert!(checked > 5600 && handed > 0, "{checked} {handed}");
    }

    /// `reset` writes a Node-checked key's default without running its
    /// schema unless Rust reproduces it: Node's probe of every such default
    /// passed `set`.
    #[test]
    fn node_checked_defaults_pass_their_schema() {
        let probes: Vec<Probe> = serde_json::from_str(include_str!(
            "../../../../contract/fixtures/settings-validation.json"
        ))
        .unwrap();
        let reg = registry().unwrap();
        let env = Env::from_iter([("HOME".to_owned(), "/home/x".to_owned())]);
        let mut seen = 0;
        for def in reg
            .registry
            .iter()
            .filter(|d| matches!(d.check, Check::Node))
        {
            let default = def.default_value(&env);
            if def.set_error(&default).is_ok() {
                seen += 1;
                continue;
            }
            assert!(
                probes
                    .iter()
                    .any(|p| p.key == def.key && p.value == default && p.error.is_none()),
                "{}",
                def.key
            );
            seen += 1;
        }
        assert_eq!(seen, 16);
    }

    #[test]
    fn address_or_cidr_follows_node() {
        for ok in [
            "127.0.0.1",
            " 10.0.0.0/8 ",
            "\u{feff}10.0.0.0/08",
            "fd00::/8",
            "::1/128",
            "::ffff:10.0.0.0/104",
            "::FFFF:10.0.0.1",
            "::ffff:10.0.0.0/128",
            "10.0.0.0/0",
        ] {
            assert!(is_address_or_cidr(ok), "{ok:?}");
        }
        for bad in [
            "a",
            "",
            "10.0.0.0/33",
            "10.0.0.0/",
            "10.0.0.0/+8",
            "10.0.0.0/8/8",
            "::ffff:10.0.0.0/95",
            "::ffff:10.0.0.0/225",
            "fd00::/129",
            "010.0.0.1",
            "1.2.3",
            "\u{85}10.0.0.1",
        ] {
            assert!(!is_address_or_cidr(bad), "{bad:?}");
        }
        let reg = registry().unwrap();
        let proxies = reg.def("security.trustedProxies").unwrap();
        assert_eq!(
            proxies
                .set_error(&serde_json::json!(["10.0.0.1", "x", "y"]))
                .unwrap()
                .unwrap(),
            "Invalid value for security.trustedProxies: must be an IP address or CIDR range (e.g. 127.0.0.1, 10.0.0.0/8, fd00::/8)"
        );
        // `isIP` takes an IPv6 zone, checked natively.
        assert_eq!(
            proxies
                .set_error(&serde_json::json!(["fe80::1%eth0/64"]))
                .unwrap(),
            None
        );
        for bad in ["fe80::1%", "fe80::1%_x", "1.2.3.4%eth0", "::ffff:1.2.3.4%x"] {
            assert!(!is_address_or_cidr(bad), "{bad:?}");
        }
        let revoked = reg.def("plugins.revokedKeys").unwrap();
        let id = format!("ed25519:{}", "0a".repeat(32));
        assert_eq!(revoked.set_error(&serde_json::json!([id])).unwrap(), None);
        assert!(
            revoked
                .set_error(&serde_json::json!([id.to_uppercase()]))
                .unwrap()
                .is_some()
        );
        // '%' hands over address lists only; a revoked key with one is refused natively.
        assert_eq!(
            revoked
                .set_error(&serde_json::json!([id, "ed25519:%41"]))
                .unwrap()
                .unwrap(),
            "Invalid value for plugins.revokedKeys: a key id, ed25519:<64 hex>"
        );
        assert_eq!(
            reg.def("plugins.registries")
                .unwrap()
                .set_error(&serde_json::json!([]))
                .unwrap(),
            None
        );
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
