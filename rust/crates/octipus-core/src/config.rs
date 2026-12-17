//! Bootstrap configuration, read from the same environment variables and
//! `.env` file as the Node backend (`src/config/bootstrap-loader.ts`,
//! `src/config/load-env-file.ts`).
//!
//! Two variables exist only on the Rust side:
//! - `OCTIPUS_UPSTREAM_URL` (required by `octipus serve`, see
//!   [`Config::require_upstream`]): `http://` origin of the Node backend the
//!   strangler front forwards to while the proxy exists.
//! - `WEB_DIST_DIR` (optional): directory with the built web app (`web/dist`).
//! - `EMBEDDED_DB_PORT` (optional, `STORAGE_MODE=embedded` only): loopback
//!   port of the bundled Postgres; unset or `0` picks a free port per start.
//!
//! Empty values count as unset, matching Node's `process.env.X || default`.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use http::Uri;

use crate::error::{ConfigError, EnvFileError, FieldError};

/// A snapshot of environment variables.
pub type Env = HashMap<String, String>;

/// A configuration value that must never appear in logs. `Debug` prints a
/// placeholder; the value is only reachable through [`Secret::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Log levels accepted by `LOG_LEVEL` (pino's level names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
    Silent,
}

impl FromStr for LogLevel {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "info" => Self::Info,
            "warn" => Self::Warn,
            "error" => Self::Error,
            "fatal" => Self::Fatal,
            "silent" => Self::Silent,
            _ => return Err(()),
        })
    }
}

/// `LOG_FORMAT`: Node prints pretty output only for the literal `pretty`, JSON
/// lines for any other value, and decides by TTY when the variable is unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Pretty,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseConfig {
    /// `DATABASE_URL`; carries the password, hence secret.
    pub url: Option<Secret>,
    /// `DATA_DIR`, unexpanded, as in Node.
    pub data_dir: String,
    pub pool_size: u32,
    pub idle_timeout: Duration,
    pub connection_timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityConfig {
    pub master_key: Option<Secret>,
    pub jwt_secret: Option<Secret>,
    pub session_secret: Option<Secret>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiConfig {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogConfig {
    pub level: LogLevel,
    /// `None`: choose by whether stdout is a terminal.
    pub format: Option<LogFormat>,
}

/// `STORAGE_MODE`. Node runs PGlite in-process for `embedded`; the Rust
/// backend runs the bundled Postgres + pgvector instead (decision D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageMode {
    /// `DATABASE_URL` names the server (the default).
    External,
    /// The bundled server on `127.0.0.1:port` (`0`: a free port per start),
    /// its cluster under `DATA_DIR`.
    Embedded { port: u16 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub storage: StorageMode,
    pub database: DatabaseConfig,
    pub security: SecurityConfig,
    pub api: ApiConfig,
    pub log: LogConfig,
    /// The front's `/metrics` token: `OCTIPUS_FRONT_METRICS_TOKEN`, else
    /// `METRICS_TOKEN`; `/metrics` is disabled (404) when both are unset.
    /// `/api/metrics` reads `METRICS_TOKEN` alone, as Node's does.
    pub metrics_token: Option<Secret>,
    /// `OCTIPUS_UPSTREAM_URL`: origin of the Node backend. Validated when set;
    /// only the server needs it ([`Config::require_upstream`]).
    pub upstream_url: Option<Uri>,
    /// `WEB_DIST_DIR`.
    pub web_dist_dir: Option<PathBuf>,
}

/// Current process environment. Variables that are not valid UTF-8 are left
/// out, so a config variable with such a value reads as unset.
#[must_use]
pub fn process_env() -> Env {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// Merge the `.env` file into `env` the way `src/config/load-env-file.ts` does:
/// the file is `ENV_FILE` if set, else `<cwd>/.env`; a missing file is fine;
/// variables already present win; nothing is read when `NODE_ENV=test` or
/// `VITEST` is set. Unlike Node, an unreadable or malformed file is an error.
///
/// # Errors
/// [`ConfigError::EnvFile`] when the file exists but cannot be parsed.
pub fn load_env_file(mut env: Env, cwd: &Path) -> Result<Env, ConfigError> {
    if env.get("NODE_ENV").is_some_and(|v| v == "test")
        || env.get("VITEST").is_some_and(|v| !v.is_empty())
    {
        return Ok(env);
    }
    // Node uses `??` here: an empty ENV_FILE is a (non-existent) path.
    let path = env
        .get("ENV_FILE")
        .map_or_else(|| cwd.join(".env"), |path| cwd.join(path));
    if env.get("ENV_FILE").is_some_and(String::is_empty) {
        return Ok(env);
    }
    if !path.exists() {
        return Ok(env);
    }
    let file_error = |source| ConfigError::EnvFile {
        path: path.clone(),
        source,
    };
    let text = std::fs::read_to_string(&path).map_err(|err| file_error(EnvFileError::Io(err)))?;
    for (key, value) in parse_env_file(&text).map_err(file_error)? {
        env.entry(key).or_insert(value);
    }
    Ok(env)
}

/// Node keeps dollar expressions and backslashes literal, except `\n` in
/// double-quoted values. Parse without consulting or mutating process state.
fn parse_env_file(text: &str) -> Result<Env, EnvFileError> {
    let normalized = text.replace("\r\n", "\n");
    let mut lines = normalized.lines().enumerate();
    let mut values = Env::new();
    while let Some((index, line)) = lines.next() {
        let line = line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let invalid = || EnvFileError::Parse { line: index + 1 };
        let line = line
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .unwrap_or(line)
            .trim_start();
        let (key, raw) = line.split_once('=').ok_or_else(invalid)?;
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .enumerate()
                .all(|(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
        {
            return Err(invalid());
        }
        let raw = raw.trim_start();
        let value = if let Some(quote @ ('\'' | '"' | '`')) = raw.chars().next() {
            let mut rest = raw[1..].to_owned();
            let end = loop {
                if let Some(end) = rest.find(quote) {
                    break end;
                }
                let (_, next) = lines.next().ok_or_else(invalid)?;
                rest.push('\n');
                rest.push_str(next);
            };
            let suffix = rest[end + 1..].trim_start();
            if !suffix.is_empty() && !suffix.starts_with('#') {
                return Err(invalid());
            }
            let value = &rest[..end];
            if quote == '"' {
                value.replace("\\n", "\n")
            } else {
                value.to_owned()
            }
        } else {
            raw.split('#')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_owned()
        };
        // Node parses a file first (last duplicate wins), then overlays the
        // existing process environment (even an existing empty value wins).
        values.insert(key.to_owned(), value);
    }
    Ok(values)
}

/// A variable that is optional in general but required by the running command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requirement {
    /// `OCTIPUS_UPSTREAM_URL` (the strangler front).
    Upstream,
    /// `DATABASE_URL` (commands that talk to Postgres, e.g. `octipus migrate`).
    DatabaseUrl,
}

impl Config {
    /// Build and validate the configuration for the server, which requires
    /// `OCTIPUS_UPSTREAM_URL`.
    ///
    /// # Errors
    /// [`ConfigError::Invalid`] listing every invalid variable.
    pub fn from_env(env: &Env) -> Result<Self, ConfigError> {
        Self::from_env_requiring(env, &[Requirement::Upstream])
    }

    /// Build and validate the configuration; `required` variables must be set.
    ///
    /// # Errors
    /// [`ConfigError::Invalid`] listing every invalid or missing variable.
    pub fn from_env_requiring(env: &Env, required: &[Requirement]) -> Result<Self, ConfigError> {
        let mut r = Reader {
            env,
            errors: Vec::new(),
        };

        let storage = match r.get("STORAGE_MODE") {
            None | Some("external") => StorageMode::External,
            Some("embedded") => StorageMode::Embedded {
                port: r.int("EMBEDDED_DB_PORT", 0, 0..=65535),
            },
            Some(other) => {
                r.fail(
                    "STORAGE_MODE",
                    format!("must be `external` or `embedded`, got `{other}`"),
                );
                StorageMode::External
            }
        };

        // Ranges follow `databaseConfigSchema` in src/config/schema.ts.
        let database = DatabaseConfig {
            url: r.secret("DATABASE_URL", 0),
            data_dir: r.get("DATA_DIR").unwrap_or("~/.octipus/data").to_owned(),
            pool_size: r.int("DB_POOL_SIZE", 10, 1..=100),
            idle_timeout: Duration::from_millis(r.int("DB_IDLE_TIMEOUT", 30_000, 0..=u64::MAX)),
            connection_timeout: Duration::from_millis(r.int(
                "DB_CONNECTION_TIMEOUT",
                10_000,
                0..=u64::MAX,
            )),
        };

        // `securityConfigSchema` requires 32+ characters. Phase 1 does not use
        // the secrets yet, so they stay optional, but a set value is checked.
        let security = SecurityConfig {
            master_key: r.secret("MASTER_KEY", 32),
            jwt_secret: r.secret("JWT_SECRET", 32),
            session_secret: r.secret("SESSION_SECRET", 32),
        };

        let host = r
            .get("API_HOST")
            .or_else(|| r.get("HOST"))
            .unwrap_or("0.0.0.0")
            .to_owned();
        let port_var = if r.get("API_PORT").is_some() {
            "API_PORT"
        } else {
            "PORT"
        };
        let api = ApiConfig {
            host,
            port: r.int(port_var, 3000, 1..=u16::MAX),
        };

        let level = match r.get("LOG_LEVEL") {
            None => LogLevel::Info,
            Some(v) => v.parse().unwrap_or_else(|()| {
                r.fail(
                    "LOG_LEVEL",
                    format!(
                        "must be one of trace, debug, info, warn, error, fatal, silent; got `{v}`"
                    ),
                );
                LogLevel::Info
            }),
        };
        let format = r.get("LOG_FORMAT").map(|v| {
            if v == "pretty" {
                LogFormat::Pretty
            } else {
                LogFormat::Json
            }
        });

        let metrics_token = r
            .secret("OCTIPUS_FRONT_METRICS_TOKEN", 0)
            .or_else(|| r.secret("METRICS_TOKEN", 0));
        let upstream_url = r.upstream_url();
        if required.contains(&Requirement::Upstream) && r.get(UPSTREAM_VAR).is_none() {
            r.fail(
                UPSTREAM_VAR,
                "required: http:// origin of the Node backend, e.g. http://127.0.0.1:3001",
            );
        }
        if required.contains(&Requirement::DatabaseUrl)
            && storage == StorageMode::External
            && database.url.is_none()
        {
            r.fail("DATABASE_URL", "required (STORAGE_MODE=external)");
        }
        let web_dist_dir = r.get("WEB_DIST_DIR").map(PathBuf::from);

        if !r.errors.is_empty() {
            return Err(ConfigError::Invalid(r.errors));
        }
        Ok(Self {
            storage,
            database,
            security,
            api,
            log: LogConfig { level, format },
            metrics_token,
            upstream_url,
            web_dist_dir,
        })
    }

    /// The Node backend origin. Always `Ok` for a configuration built with
    /// [`Requirement::Upstream`].
    ///
    /// # Errors
    /// [`ConfigError::Invalid`] naming `OCTIPUS_UPSTREAM_URL` when it is unset.
    pub fn require_upstream(&self) -> Result<&Uri, ConfigError> {
        self.upstream_url.as_ref().ok_or_else(|| {
            ConfigError::Invalid(vec![FieldError {
                var: UPSTREAM_VAR,
                message: "required".into(),
            }])
        })
    }
}

const UPSTREAM_VAR: &str = "OCTIPUS_UPSTREAM_URL";

struct Reader<'a> {
    env: &'a Env,
    errors: Vec<FieldError>,
}

impl<'a> Reader<'a> {
    fn get(&self, var: &str) -> Option<&'a str> {
        self.env
            .get(var)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    fn fail(&mut self, var: &'static str, message: impl Into<String>) {
        self.errors.push(FieldError {
            var,
            message: message.into(),
        });
    }

    fn int<T>(&mut self, var: &'static str, default: T, range: std::ops::RangeInclusive<T>) -> T
    where
        T: FromStr + PartialOrd + fmt::Display + Copy,
    {
        let Some(raw) = self.get(var) else {
            return default;
        };
        // Node's `parseInt` ignores surrounding whitespace (e.g. `API_PORT=" 4000\r"`
        // from a CRLF `.env`); trailing garbage stays an error here, stricter than Node.
        match raw.trim().parse::<T>() {
            Ok(v) if range.contains(&v) => v,
            _ => {
                self.fail(
                    var,
                    format!(
                        "must be an integer from {} to {}, got `{raw}`",
                        range.start(),
                        range.end()
                    ),
                );
                default
            }
        }
    }

    fn secret(&mut self, var: &'static str, min_len: usize) -> Option<Secret> {
        let value = self.get(var)?;
        // JavaScript/Zod string length counts UTF-16 code units.
        if value.encode_utf16().count() < min_len {
            // The value itself is never echoed.
            self.fail(var, format!("must be at least {min_len} characters"));
        }
        Some(Secret::new(value))
    }

    fn upstream_url(&mut self) -> Option<Uri> {
        const VAR: &str = UPSTREAM_VAR;
        let raw = self.get(VAR)?;
        let uri = match raw.parse::<Uri>() {
            Ok(uri) => uri,
            Err(err) => {
                self.fail(VAR, format!("not a valid URL ({err})"));
                return None;
            }
        };
        // ponytail: plain http only, the Node backend sits on loopback or the
        // internal network; add a TLS connector if it ever has to be remote.
        let problem = if uri.scheme_str() != Some("http") {
            Some("must use the http:// scheme")
        } else if uri.authority().is_none() {
            Some("must include a host")
        } else if uri.authority().is_some_and(|a| a.as_str().contains('@')) {
            Some("must not contain credentials")
        } else if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
            Some("must be an origin without path or query")
        } else {
            None
        };
        if let Some(problem) = problem {
            self.fail(VAR, problem);
            return None;
        }
        Some(uri)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const UPSTREAM: (&str, &str) = ("OCTIPUS_UPSTREAM_URL", "http://127.0.0.1:3001");

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn invalid_vars(err: ConfigError) -> Vec<&'static str> {
        match err {
            ConfigError::Invalid(errors) => errors.into_iter().map(|e| e.var).collect(),
            ConfigError::EnvFile { .. } => panic!("expected Invalid, got {err}"),
        }
    }

    #[test]
    fn defaults_match_node_bootstrap_loader() {
        let c = Config::from_env(&env(&[UPSTREAM])).unwrap();
        assert_eq!(c.database.url, None);
        assert_eq!(c.database.data_dir, "~/.octipus/data");
        assert_eq!(c.database.pool_size, 10);
        assert_eq!(c.database.idle_timeout, Duration::from_secs(30));
        assert_eq!(c.database.connection_timeout, Duration::from_secs(10));
        assert_eq!(
            c.api,
            ApiConfig {
                host: "0.0.0.0".into(),
                port: 3000
            }
        );
        assert_eq!(
            c.log,
            LogConfig {
                level: LogLevel::Info,
                format: None
            }
        );
        assert_eq!(c.metrics_token, None);
        assert_eq!(c.require_upstream().unwrap(), "http://127.0.0.1:3001");
        assert_eq!(c.web_dist_dir, None);
    }

    #[test]
    fn api_host_and_port_take_precedence_over_host_and_port() {
        let both = env(&[
            UPSTREAM,
            ("API_HOST", "127.0.0.1"),
            ("HOST", "::"),
            ("API_PORT", "4000"),
            ("PORT", "5000"),
        ]);
        let c = Config::from_env(&both).unwrap();
        assert_eq!(
            c.api,
            ApiConfig {
                host: "127.0.0.1".into(),
                port: 4000
            }
        );

        // Empty counts as unset, like Node's `||`.
        let fallback = env(&[
            UPSTREAM,
            ("API_HOST", ""),
            ("HOST", "::"),
            ("API_PORT", ""),
            ("PORT", "5000"),
        ]);
        let c = Config::from_env(&fallback).unwrap();
        assert_eq!(
            c.api,
            ApiConfig {
                host: "::".into(),
                port: 5000
            }
        );
    }

    #[test]
    fn numeric_vars_ignore_surrounding_whitespace_like_node_parse_int() {
        let padded = env(&[
            UPSTREAM,
            ("API_PORT", " 4000\r"),
            ("DB_POOL_SIZE", "\t20 "),
            ("DB_IDLE_TIMEOUT", " 5000"),
            ("DB_CONNECTION_TIMEOUT", "2500\n"),
        ]);
        let c = Config::from_env(&padded).unwrap();
        assert_eq!(c.api.port, 4000);
        assert_eq!(c.database.pool_size, 20);
        assert_eq!(c.database.idle_timeout, Duration::from_secs(5));
        assert_eq!(c.database.connection_timeout, Duration::from_millis(2500));

        // PORT fallback is trimmed too; whitespace-only is NaN in Node, an error here.
        let c = Config::from_env(&env(&[UPSTREAM, ("PORT", " 5000 ")])).unwrap();
        assert_eq!(c.api.port, 5000);
        assert_eq!(
            invalid_vars(Config::from_env(&env(&[UPSTREAM, ("API_PORT", "  ")])).unwrap_err()),
            ["API_PORT"]
        );
    }

    #[test]
    fn every_invalid_field_is_reported() {
        let bad = env(&[
            ("DB_POOL_SIZE", "0"),
            ("DB_IDLE_TIMEOUT", "-1"),
            ("PORT", "70000"),
            ("LOG_LEVEL", "verbose"),
            ("JWT_SECRET", "short"),
        ]);
        assert_eq!(
            invalid_vars(Config::from_env(&bad).unwrap_err()),
            [
                "DB_POOL_SIZE",
                "DB_IDLE_TIMEOUT",
                "JWT_SECRET",
                "PORT",
                "LOG_LEVEL",
                "OCTIPUS_UPSTREAM_URL"
            ]
        );
    }

    #[test]
    fn upstream_and_database_url_are_required_only_on_demand() {
        let c = Config::from_env_requiring(&Env::new(), &[]).unwrap();
        assert_eq!(c.upstream_url, None);
        assert_eq!(
            invalid_vars(c.require_upstream().unwrap_err()),
            ["OCTIPUS_UPSTREAM_URL"]
        );
        let err =
            Config::from_env_requiring(&env(&[("DB_POOL_SIZE", "0")]), &[Requirement::DatabaseUrl])
                .unwrap_err();
        assert_eq!(invalid_vars(err), ["DB_POOL_SIZE", "DATABASE_URL"]);
        let c = Config::from_env_requiring(
            &env(&[("DATABASE_URL", "postgres://db/x")]),
            &[Requirement::DatabaseUrl],
        )
        .unwrap();
        assert_eq!(c.database.url.unwrap().expose(), "postgres://db/x");
    }

    #[test]
    fn embedded_storage_mode_needs_no_database_url() {
        let embedded = ("STORAGE_MODE", "embedded");
        let c = Config::from_env_requiring(&env(&[embedded]), &[Requirement::DatabaseUrl]).unwrap();
        assert_eq!(c.storage, StorageMode::Embedded { port: 0 });
        let c =
            Config::from_env(&env(&[UPSTREAM, embedded, ("EMBEDDED_DB_PORT", "5544")])).unwrap();
        assert_eq!(c.storage, StorageMode::Embedded { port: 5544 });
        assert_eq!(
            invalid_vars(
                Config::from_env(&env(&[UPSTREAM, embedded, ("EMBEDDED_DB_PORT", "x")]))
                    .unwrap_err()
            ),
            ["EMBEDDED_DB_PORT"]
        );
        assert_eq!(
            invalid_vars(Config::from_env(&env(&[UPSTREAM, ("STORAGE_MODE", "x")])).unwrap_err()),
            ["STORAGE_MODE"]
        );
    }

    #[test]
    fn upstream_url_must_be_an_http_origin() {
        for bad in [
            "https://node:3001",
            "node:3001",
            "http://node:3001/api",
            "http://node:3001/?a=1",
            "not a url",
        ] {
            let err = Config::from_env(&env(&[("OCTIPUS_UPSTREAM_URL", bad)])).unwrap_err();
            assert_eq!(invalid_vars(err), ["OCTIPUS_UPSTREAM_URL"], "{bad}");
        }
        let c = Config::from_env(&env(&[("OCTIPUS_UPSTREAM_URL", "http://node:3001/")])).unwrap();
        let upstream = c.require_upstream().unwrap();
        assert_eq!(upstream.authority().unwrap().as_str(), "node:3001");
    }

    #[test]
    fn log_settings_follow_pino_names() {
        let c = Config::from_env(&env(&[
            UPSTREAM,
            ("LOG_LEVEL", "silent"),
            ("LOG_FORMAT", "pretty"),
        ]))
        .unwrap();
        assert_eq!(
            c.log,
            LogConfig {
                level: LogLevel::Silent,
                format: Some(LogFormat::Pretty)
            }
        );
        let c = Config::from_env(&env(&[UPSTREAM, ("LOG_FORMAT", "anything")])).unwrap();
        assert_eq!(c.log.format, Some(LogFormat::Json));
    }

    #[test]
    fn front_metrics_token_wins_over_metrics_token() {
        let both = [
            UPSTREAM,
            ("METRICS_TOKEN", "app-token"),
            ("OCTIPUS_FRONT_METRICS_TOKEN", "front-token"),
        ];
        let c = Config::from_env(&env(&both)).unwrap();
        assert_eq!(c.metrics_token.unwrap().expose(), "front-token");
        let c = Config::from_env(&env(&[
            UPSTREAM,
            ("METRICS_TOKEN", "app-token"),
            ("OCTIPUS_FRONT_METRICS_TOKEN", ""),
        ]))
        .unwrap();
        assert_eq!(c.metrics_token.unwrap().expose(), "app-token");
    }

    #[test]
    fn secrets_never_appear_in_debug_or_errors() {
        let pw = "hunter2-database-password";
        let key = "k".repeat(40);
        let e = env(&[
            UPSTREAM,
            ("DATABASE_URL", &format!("postgres://u:{pw}@db/x")),
            ("MASTER_KEY", &key),
            ("METRICS_TOKEN", "metrics-token-value"),
        ]);
        let c = Config::from_env(&e).unwrap();
        let dbg = format!("{c:?}");
        assert!(
            !dbg.contains(pw) && !dbg.contains(&key) && !dbg.contains("metrics-token-value"),
            "{dbg}"
        );
        assert_eq!(c.metrics_token.unwrap().expose(), "metrics-token-value");

        let err = Config::from_env(&env(&[UPSTREAM, ("SESSION_SECRET", "too-short-secret")]))
            .unwrap_err();
        assert!(!err.to_string().contains("too-short-secret"));
    }

    #[test]
    fn env_file_fills_gaps_but_existing_vars_win() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".env"),
            "PORT=4000\nAPI_HOST=file-host\n# comment\n",
        )
        .unwrap();
        let merged = load_env_file(env(&[("API_HOST", "process-host")]), dir.path()).unwrap();
        assert_eq!(merged["PORT"], "4000");
        assert_eq!(merged["API_HOST"], "process-host");
    }

    #[test]
    fn env_file_variable_selects_the_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), "PORT=1\n").unwrap();
        let other = dir.path().join("custom.env");
        fs::write(&other, "PORT=2\n").unwrap();
        let merged =
            load_env_file(env(&[("ENV_FILE", other.to_str().unwrap())]), dir.path()).unwrap();
        assert_eq!(merged["PORT"], "2");
    }

    #[test]
    fn env_file_is_skipped_under_test_and_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), "PORT=4000\n").unwrap();
        for skip in [("NODE_ENV", "test"), ("VITEST", "true")] {
            let merged = load_env_file(env(&[skip]), dir.path()).unwrap();
            assert!(!merged.contains_key("PORT"), "{skip:?}");
        }
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(load_env_file(env(&[]), empty.path()).unwrap(), env(&[]));
    }

    #[test]
    fn malformed_env_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), "GOOD=1\nthis line is broken\n").unwrap();
        let err = load_env_file(env(&[]), dir.path()).unwrap_err();
        assert!(matches!(err, ConfigError::EnvFile { .. }), "{err}");
        assert!(err.to_string().contains(".env"));
    }
}
