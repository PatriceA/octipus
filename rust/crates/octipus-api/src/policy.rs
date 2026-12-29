//! The managed policy file (docs/POLICY.md): an operator's limits that nobody
//! can lift from inside Octipus. Settings locked to a value, outside chat
//! adapters off, browser tools off, guest links off, a cap on vendor CLIs'
//! permission mode.
//!
//! The file is read once, when the server starts. A file that cannot be read
//! or does not check out stops the start: running without a limit the
//! operator wrote down is worse than not running.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use octipus_core::config::Env;
use octipus_tools::cli_agent::cap::{self, ModeCap};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;

use crate::routes::settings::serialize;
use crate::settings_registry::registry;

/// Read when it exists, whatever the environment says.
pub const SYSTEM_PATH: &str = "/etc/octipus/policy.toml";
/// Where the file is when [`SYSTEM_PATH`] does not exist.
pub const PATH_VARIABLE: &str = "OCTIPUS_POLICY_FILE";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    settings: BTreeMap<String, toml::Value>,
    #[serde(default)]
    disable: Disable,
    #[serde(default)]
    vendor_cli: VendorCli,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct VendorCli {
    max_mode: Option<ModeCap>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Disable {
    #[serde(default)]
    channels: bool,
    #[serde(default)]
    browser: bool,
    #[serde(default)]
    guest_links: bool,
}

/// A checked policy. The default limits nothing.
#[derive(Debug, Default, PartialEq)]
pub struct Policy {
    settings: BTreeMap<String, Value>,
    pub channels_off: bool,
    pub browser_off: bool,
    pub guest_links_off: bool,
    pub max_cli_mode: Option<ModeCap>,
}

impl Policy {
    /// The keys nobody can change, with their values.
    pub fn locked(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.settings.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Why `key` cannot be changed, when the policy locks it.
    #[must_use]
    pub fn refusal(&self, key: &str) -> Option<String> {
        self.settings
            .contains_key(key)
            .then(|| format!("{key} is locked by the policy file of this Octipus"))
    }

    /// What the file does, one line per limit.
    #[must_use]
    pub fn summary(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .locked()
            .map(|(k, v)| format!("locks {k} = {v}"))
            .collect();
        if self.channels_off {
            lines.push(
                "turns off the Telegram, Slack, Discord, Mattermost, Teams, WhatsApp and email chats".into(),
            );
        }
        if self.browser_off {
            lines.push("turns off the browser tools".into());
        }
        if self.guest_links_off {
            lines.push("turns off guest links to conversations".into());
        }
        if let Some(cap) = self.max_cli_mode {
            lines.push(format!(
                "holds vendor CLIs' own tools to the permission mode \"{}\"",
                cap.name()
            ));
        }
        lines
    }
}

/// Why `value` cannot be locked for `key`.
fn setting_problem(key: &str, value: &Value) -> Option<String> {
    let Some(reg) = registry() else {
        return Some("the list of settings is unreadable".into());
    };
    let Some(def) = reg.def(key) else {
        return Some(format!(
            "{key}: unknown setting (write the whole key in quotes, as \"plugins.requireSignature\")"
        ));
    };
    if def.is_secret {
        return Some(format!(
            "{key}: a secret cannot be locked; keep it in the vault or the environment"
        ));
    }
    match def.set_error(value) {
        Ok(problem) => problem.map(|p| format!("{key}: {p}")),
        Err(_) => Some(format!(
            "{key}: this setting cannot be checked from a file, so it cannot be locked"
        )),
    }
}

/// The policy in `text`, or everything that is wrong with it.
///
/// # Errors
/// One line per problem.
pub fn parse(text: &str) -> Result<Policy, Vec<String>> {
    let file: File = toml::from_str(text).map_err(|e| vec![e.to_string()])?;
    let mut problems = Vec::new();
    let mut settings = BTreeMap::new();
    for (key, value) in file.settings {
        match serde_json::to_value(value) {
            Ok(value) => {
                problems.extend(setting_problem(&key, &value));
                settings.insert(key, value);
            }
            Err(e) => problems.push(format!("{key}: {e}")),
        }
    }
    if problems.is_empty() {
        Ok(Policy {
            settings,
            channels_off: file.disable.channels,
            browser_off: file.disable.browser,
            guest_links_off: file.disable.guest_links,
            max_cli_mode: file.vendor_cli.max_mode,
        })
    } else {
        Err(problems)
    }
}

/// The file in force: [`SYSTEM_PATH`], else the one [`PATH_VARIABLE`] names.
#[must_use]
pub fn locate(env: &Env) -> Option<PathBuf> {
    let system = Path::new(SYSTEM_PATH);
    // `try_exists`: a file that cannot be looked at is not "no file".
    if system.try_exists().unwrap_or(true) {
        return Some(system.to_owned());
    }
    env.get(PATH_VARIABLE)
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
}

/// Reads and checks the file at `path`.
///
/// # Errors
/// One line per problem, the file that cannot be read included.
pub fn read(path: &Path) -> Result<Policy, Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| vec![e.to_string()])?;
    parse(&text)
}

static CURRENT: OnceLock<Policy> = OnceLock::new();

/// Puts `policy` in force for this process. Only the first call counts.
pub fn install(policy: Policy) {
    if let Some(mode) = policy.max_cli_mode {
        cap::install(mode);
    }
    let _ = CURRENT.set(policy);
}

/// The policy in force; one that limits nothing when none was installed.
pub fn current() -> &'static Policy {
    CURRENT.get_or_init(Policy::default)
}

/// Writes the locked values into the settings, before anything reads them, so
/// that every reader sees them.
///
/// # Errors
/// The database error.
pub async fn apply(db: &PgPool, policy: &Policy) -> Result<(), sqlx::Error> {
    let Some(reg) = registry() else {
        return Ok(());
    };
    for (key, value) in policy.locked() {
        let Some(def) = reg.def(key) else {
            continue;
        };
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category, description)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value,
                value_type = EXCLUDED.value_type, updated_by = NULL, updated_at = now()",
        )
        .bind(key)
        .bind(serialize(value))
        .bind(&def.value_type)
        .bind(&def.category)
        .bind(&def.description)
        .execute(db)
        .await?;
        // The shared cache must not answer with the value from before.
        sqlx::query("DELETE FROM kv_store WHERE key = $1")
            .bind(format!("settings:{key}"))
            .execute(db)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_is_read_or_every_problem_is_named() {
        let policy =
            parse("[settings]\n\"plugins.requireSignature\" = true\n[disable]\nbrowser = true\n")
                .unwrap_or_else(|p| unreachable!("{p:?}"));
        assert!(policy.browser_off && !policy.channels_off);
        assert!(policy.refusal("plugins.requireSignature").is_some());
        assert!(policy.refusal("plugins.trustedPublishers").is_none());
        assert_eq!(policy.summary().len(), 2);
        assert_eq!(parse(""), Ok(Policy::default()));
        let no_guests = parse("[disable]\nguest_links = true\n").map(|p| p.guest_links_off);
        assert_eq!(no_guests, Ok(true));

        let problems = parse(
            "[settings]\n\"no.such\" = 1\n\"plugins.requireSignature\" = \"yes\"\n\"telegram.botToken\" = \"x\"\n",
        )
        .err()
        .unwrap_or_default();
        assert_eq!(problems.len(), 3, "{problems:?}");
        // A limit this version does not know is refused, not skipped.
        assert!(parse("[permissions]\nmax = \"ask\"\n").is_err());
        assert!(parse("[disable]\nrelay = true\n").is_err());
        let capped = parse("[vendor_cli]\nmax_mode = \"safe\"\n").map(|p| p.max_cli_mode);
        assert_eq!(capped, Ok(Some(ModeCap::Safe)));
        // `full` caps nothing; writing it is a mistake worth naming.
        assert!(parse("[vendor_cli]\nmax_mode = \"full\"\n").is_err());
    }
}
