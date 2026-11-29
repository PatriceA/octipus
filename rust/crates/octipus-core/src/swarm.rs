//! The runtime `swarm` section (`swarmConfigSchema` in `src/config/schema.ts`,
//! defaults in `src/config/defaults.ts`), resolved from the settings rows the
//! way `loadRuntimeConfig` / `refreshConfigKey` lay them over the defaults:
//! one dotted key per leaf (`swarm.levelDefaults.agent.wallMs`), a missing
//! leaf keeps its default.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;

/// `TOKEN_BUDGET_DEFAULTS` (`src/shared/token-budget-defaults.ts`), swarm part.
pub const ROOT_TOKENS: u64 = 2_000_000;
pub const AGENT_TOKENS: u64 = 800_000;
pub const SUBAGENT_TOKENS: u64 = 300_000;

/// One depth's envelope (`swarm.levelDefaults.<root|agent|subagent>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelDefault {
    pub tokens: u64,
    pub wall: Duration,
    pub fan_out: u32,
    pub max_pending_detached: u32,
}

/// `swarm.levelDefaults`; `Default` is Node's `src/config/defaults.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelDefaults {
    pub root: LevelDefault,
    pub agent: LevelDefault,
    pub subagent: LevelDefault,
}

impl Default for LevelDefaults {
    fn default() -> Self {
        let hour = Duration::from_hours(1);
        Self {
            root: LevelDefault {
                tokens: ROOT_TOKENS,
                wall: hour * 10,
                fan_out: 6,
                max_pending_detached: 6,
            },
            agent: LevelDefault {
                tokens: AGENT_TOKENS,
                wall: hour,
                fan_out: 4,
                max_pending_detached: 3,
            },
            subagent: LevelDefault {
                tokens: SUBAGENT_TOKENS,
                wall: hour,
                fan_out: 0,
                max_pending_detached: 0,
            },
        }
    }
}

impl LevelDefaults {
    /// `getLevelDefault(depth)`; depths past 2 read as subagent.
    #[must_use]
    pub const fn get(&self, depth: u8) -> LevelDefault {
        match depth {
            0 => self.root,
            1 => self.agent,
            _ => self.subagent,
        }
    }
}

/// `getConfig().swarm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwarmConfig {
    pub per_user_spawns_per_minute: u32,
    /// Row-staleness threshold of the orphan reaper and the ledger reconcile.
    pub orphan_reaper_interval: Duration,
    pub contract_retries: u32,
    pub worktree_isolation: bool,
    pub worktree_link_node_modules: bool,
    pub level_defaults: LevelDefaults,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            per_user_spawns_per_minute: 30,
            orphan_reaper_interval: Duration::from_mins(10),
            contract_retries: 1,
            worktree_isolation: false,
            worktree_link_node_modules: true,
            level_defaults: LevelDefaults::default(),
        }
    }
}

impl SwarmConfig {
    /// The section from the resolved settings (key → value, as the settings
    /// cache holds them). A leaf outside the schema's range keeps its default.
    ///
    /// Deviation: Node refuses such a value when it is written (the registry
    /// validates) and fails the whole config parse at boot; a row that slipped
    /// past both is ignored here rather than stopping the process.
    #[must_use]
    pub fn from_settings(settings: &HashMap<String, Value>) -> Self {
        let d = Self::default();
        let num = |key: &str, min: f64, max: f64| -> Option<u64> {
            let v = settings.get(&format!("swarm.{key}"))?.as_f64()?;
            if v.is_finite() && v >= min && v <= max {
                // In range and non-negative; fractional values truncate.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                Some(v as u64)
            } else {
                warn_out_of_range(key);
                None
            }
        };
        let small = |key: &str, min: f64, max: f64, default: u32| {
            num(key, min, max)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(default)
        };
        let level = |name: &str, def: LevelDefault| LevelDefault {
            tokens: num(&format!("levelDefaults.{name}.tokens"), 1_000.0, f64::MAX)
                .unwrap_or(def.tokens),
            wall: num(&format!("levelDefaults.{name}.wallMs"), 10_000.0, f64::MAX)
                .map_or(def.wall, Duration::from_millis),
            fan_out: small(
                &format!("levelDefaults.{name}.fanOut"),
                0.0,
                20.0,
                def.fan_out,
            ),
            // No schema default: absent → the depth's own (getLevelDefault).
            max_pending_detached: small(
                &format!("levelDefaults.{name}.maxPendingDetached"),
                0.0,
                10.0,
                def.max_pending_detached,
            ),
        };
        let flag = |key: &str, default: bool| {
            settings
                .get(&format!("swarm.{key}"))
                .and_then(Value::as_bool)
                .unwrap_or(default)
        };
        Self {
            per_user_spawns_per_minute: small(
                "perUserSpawnsPerMinute",
                1.0,
                1_000.0,
                d.per_user_spawns_per_minute,
            ),
            orphan_reaper_interval: num("orphanReaperIntervalMs", 30_000.0, f64::MAX)
                .map_or(d.orphan_reaper_interval, Duration::from_millis),
            contract_retries: small("contractRetries", 0.0, 5.0, d.contract_retries),
            worktree_isolation: flag("worktreeIsolation", d.worktree_isolation),
            worktree_link_node_modules: flag(
                "worktreeLinkNodeModules",
                d.worktree_link_node_modules,
            ),
            level_defaults: LevelDefaults {
                root: level("root", d.level_defaults.root),
                agent: level("agent", d.level_defaults.agent),
                subagent: level("subagent", d.level_defaults.subagent),
            },
        }
    }
}

// ponytail: octipus-core has no logger dependency; stderr is enough for a
// value the settings registry already refuses on write.
fn warn_out_of_range(key: &str) {
    eprintln!("swarm.{key}: stored value outside the schema range — using the default");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rows_override_leaves_and_bad_values_keep_defaults() {
        let rows: HashMap<String, Value> = [
            ("swarm.levelDefaults.agent.tokens", json!(50_000)),
            ("swarm.levelDefaults.agent.wallMs", json!(20_000)),
            ("swarm.levelDefaults.agent.fanOut", json!(2)),
            ("swarm.levelDefaults.subagent.tokens", json!(10)), // < min 1000
            ("swarm.contractRetries", json!(3)),
            ("swarm.worktreeIsolation", json!(true)),
            ("swarm.orphanReaperIntervalMs", json!("soon")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let c = SwarmConfig::from_settings(&rows);
        let agent = c.level_defaults.agent;
        assert_eq!(agent.tokens, 50_000);
        assert_eq!(agent.wall, Duration::from_secs(20));
        assert_eq!(agent.fan_out, 2);
        assert_eq!(agent.max_pending_detached, 3, "absent → depth default");
        assert_eq!(c.level_defaults.subagent, LevelDefaults::default().subagent);
        assert_eq!(c.level_defaults.root, LevelDefaults::default().root);
        assert_eq!(c.contract_retries, 3);
        assert!(c.worktree_isolation);
        assert_eq!(c.orphan_reaper_interval, Duration::from_mins(10));
        assert_eq!(
            SwarmConfig::from_settings(&HashMap::new()),
            SwarmConfig::default()
        );
    }
}
