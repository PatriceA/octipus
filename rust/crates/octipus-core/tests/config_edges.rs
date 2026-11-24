//! Configuration tests use snapshots and private temporary files, never the host environment.
use std::collections::HashMap;
use std::fs;
use std::time::{Duration, Instant};

use octipus_core::config::{Env, load_env_file};
use octipus_core::{Config, ConfigError};

fn env(pairs: &[(&str, &str)]) -> Env {
    let mut env = HashMap::from([(
        "OCTIPUS_UPSTREAM_URL".into(),
        "http://127.0.0.1:3001".into(),
    )]);
    env.extend(pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())));
    env
}

#[test]
fn numeric_boundaries_and_invalid_inputs() {
    for (key, accepted, rejected) in [
        (
            "DB_POOL_SIZE",
            vec!["1", "100"],
            vec!["0", "101", "-1", "1.5", "abc"],
        ),
        (
            "API_PORT",
            vec!["1", "65535"],
            vec!["0", "65536", "-1", "NaN"],
        ),
        (
            "DB_IDLE_TIMEOUT",
            vec!["0", "1"],
            vec!["-1", "18446744073709551616"],
        ),
        ("DB_CONNECTION_TIMEOUT", vec!["0", "1"], vec!["-1", "no"]),
    ] {
        for value in accepted {
            assert!(
                Config::from_env(&env(&[(key, value)])).is_ok(),
                "{key}={value}"
            );
        }
        for value in rejected {
            let ConfigError::Invalid(errors) = Config::from_env(&env(&[(key, value)])).unwrap_err()
            else {
                panic!("expected field errors");
            };
            assert_eq!(errors.len(), 1, "{key}={value}: {errors:?}");
            assert_eq!(errors[0].var, key);
        }
    }
}

#[test]
fn empty_values_use_defaults_and_process_empty_values_still_win() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".env"), "API_PORT=4444\n").unwrap();
    let merged = load_env_file(env(&[("API_PORT", ""), ("HOST", "::1")]), dir.path()).unwrap();
    let config = Config::from_env(&merged).unwrap();
    assert_eq!(config.api.port, 3000);
    assert_eq!(config.api.host, "::1");
}

#[test]
fn relative_env_file_resolves_against_supplied_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("qa-relative.env"), "API_PORT=4444\n").unwrap();
    let merged = load_env_file(env(&[("ENV_FILE", "qa-relative.env")]), dir.path()).unwrap();
    assert_eq!(merged.get("API_PORT").map(String::as_str), Some("4444"));
}

#[test]
fn env_values_remain_literal_like_node() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".env"), "QA_BASE=base\nQA_LITERAL=${QA_BASE}/$QA_BASE\nQA_DOUBLE=\"${QA_BASE}\"\nQA_SINGLE='${QA_BASE}'\nQA_DUP=first\nQA_DUP=second\n").unwrap();
    let merged = load_env_file(env(&[]), dir.path()).unwrap();
    assert_eq!(merged["QA_LITERAL"], "${QA_BASE}/$QA_BASE");
    assert_eq!(merged["QA_DOUBLE"], "${QA_BASE}");
    assert_eq!(merged["QA_SINGLE"], "${QA_BASE}");
    assert_eq!(merged["QA_DUP"], "second");
}

#[test]
fn env_quotes_comments_multiline_and_export_follow_node() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".env"), "export QA_A = value # comment\nQA_B=\"line1\\nline2\"\nQA_C='line1\nline2'\nQA_D=`text # literal`\nQA_E=\"back\\tstill-literal\"\n").unwrap();
    let merged = load_env_file(env(&[]), dir.path()).unwrap();
    assert_eq!(merged["QA_A"], "value");
    assert_eq!(merged["QA_B"], "line1\nline2");
    assert_eq!(merged["QA_C"], "line1\nline2");
    assert_eq!(merged["QA_D"], "text # literal");
    assert_eq!(merged["QA_E"], r"back\tstill-literal");
}

#[test]
fn malformed_file_diagnostics_do_not_echo_contents() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join(".env"),
        "QA_BROKEN='test-only-sensitive-marker\n",
    )
    .unwrap();
    let err = load_env_file(env(&[]), dir.path()).unwrap_err();
    assert!(!format!("{err:?} {err}").contains("test-only-sensitive-marker"));
}

#[test]
fn optional_secret_length_boundaries_and_redaction() {
    for field in ["MASTER_KEY", "JWT_SECRET", "SESSION_SECRET"] {
        for length in [31, 32, 33] {
            let value = "x".repeat(length);
            let result = Config::from_env(&env(&[(field, &value)]));
            assert_eq!(result.is_ok(), length >= 32, "{field}: {length}");
            assert!(!format!("{result:?}").contains(&value));
        }
    }
    for length in [15, 16] {
        let value = "🦀".repeat(length);
        assert_eq!(
            Config::from_env(&env(&[("JWT_SECRET", &value)])).is_ok(),
            length == 16
        );
    }
}

#[test]
fn origin_credentials_are_rejected_without_echoing_them() {
    let result = Config::from_env(&env(&[(
        "OCTIPUS_UPSTREAM_URL",
        "http://qa-user:test-only-password@localhost:3001",
    )]));
    let error = result.unwrap_err();
    assert!(error.to_string().contains("OCTIPUS_UPSTREAM_URL"));
    assert!(!format!("{error:?} {error}").contains("test-only-password"));
}

#[test]
fn env_crlf_bom_export_tabs_and_explicit_empty_file_path() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join(".env"),
        "\u{feff}export\tQA_A=value\r\nQA_B=\"a\\rb\"\r\n",
    )
    .unwrap();
    let merged = load_env_file(env(&[]), dir.path()).unwrap();
    assert_eq!(merged["QA_A"], "value");
    assert_eq!(merged["QA_B"], r"a\rb");
    let empty = env(&[("ENV_FILE", "")]);
    assert_eq!(load_env_file(empty.clone(), dir.path()).unwrap(), empty);
}

#[test]
fn config_validation_benchmark() {
    let env = env(&[("DB_POOL_SIZE", "100"), ("API_PORT", "65535")]);
    let started = Instant::now();
    for _ in 0..10_000 {
        std::hint::black_box(Config::from_env(std::hint::black_box(&env)).unwrap());
    }
    eprintln!(
        "config validation: 10000 iterations in {:?}",
        started.elapsed()
    );
    // Timing is evidence only: machine load must not turn correctness into a flaky test.
    assert_eq!(
        Config::from_env(&env).unwrap().database.idle_timeout,
        Duration::from_secs(30)
    );
}
