//! Public manifest-runtime contract boundaries; no filesystem or shared state.
use std::time::Instant;

use octipus_core::plugin_runtime::{PluginRuntime, runtime_problems};
use serde_json::{Value, json};

fn manifest(entry: &str) -> Value {
    json!({
        "runtime": "wasm", "name": "echo-wasm", "entry": entry,
        "tools": {"echo": {"effect": "read", "description": "Echo"}},
    })
}

#[test]
fn wasm_entry_length_accepts_300_and_rejects_301_characters() {
    for (length, expected) in [
        (299, vec![]),
        (300, vec![]),
        (
            301,
            vec!["Too big: expected string to have <=300 characters".to_owned()],
        ),
    ] {
        let entry = format!("{}.wasm", "a".repeat(length - 5));
        assert_eq!(runtime_problems(&manifest(&entry)), expected, "{length}");
    }
}

#[test]
fn wasm_entry_depth_accepts_ten_directories_and_rejects_eleven() {
    for depth in [0, 1, 9, 10, 11] {
        let entry = format!("{}echo.wasm", "dir/".repeat(depth));
        let problems = runtime_problems(&manifest(&entry));
        assert_eq!(problems.is_empty(), depth <= 10, "{depth}: {problems:?}");
    }
}

#[test]
fn wasm_refuses_unsafe_paths_and_non_component_extensions() {
    for entry in [
        "/echo.wasm",
        "../echo.wasm",
        "a/../echo.wasm",
        "./echo.wasm",
        "a//echo.wasm",
        "a\\echo.wasm",
        "C:/echo.wasm",
        "%2e%2e/echo.wasm",
        "echo.wasm\n",
        "echo.wasm\0",
        "echo.WASM",
        "echo.wasm.js",
        "echo.js",
        "echo.mjs",
        "echo.wasm/",
        "",
        "écho.wasm",
    ] {
        let problems = runtime_problems(&manifest(entry));
        assert!(!problems.is_empty(), "accepted {entry:?}");
        assert!(
            problems.iter().all(|p| p.starts_with("entry:")),
            "{problems:?}"
        );
    }
}

#[test]
fn malformed_runtime_and_entry_types_return_field_errors() {
    for value in [json!(false), json!(0), json!([]), json!({}), json!("WASM")] {
        let mut m = manifest("echo.wasm");
        m["runtime"] = value;
        assert_eq!(PluginRuntime::of(&m), None);
        assert_eq!(
            runtime_problems(&m),
            ["Invalid option: expected one of \"package\"|\"in-process\"|\"wasm\"",]
        );
    }
    for (value, kind) in [
        (json!(false), "boolean"),
        (json!(0), "number"),
        (json!([]), "array"),
        (json!({}), "object"),
    ] {
        let mut m = manifest("echo.wasm");
        m["entry"] = value;
        // A type failure skips the missing-tools/server checks, as in zod.
        m["tools"] = Value::Null;
        m["server"] = json!({"command": "unused"});
        assert_eq!(
            runtime_problems(&m),
            [format!("Invalid input: expected string, received {kind}")]
        );
    }
    // A failed string check does not: the cross-field checks still run.
    let mut m = manifest("echo.mjs");
    m["server"] = json!({"command": "unused"});
    let problems = runtime_problems(&m);
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].starts_with("entry: for runtime \"wasm\""));
    assert!(problems[1].starts_with("server: a wasm plugin"));
}

#[test]
fn missing_required_fields_report_both_errors_and_optional_fields_stay_allowed() {
    let mut m = manifest("echo.wasm");
    let o = m.as_object_mut().unwrap();
    o.remove("entry");
    o.remove("tools");
    assert_eq!(
        runtime_problems(&m),
        [
            "entry: required for runtime \"wasm\" (the .wasm component)",
            "tools: required (declare at least one tool)",
        ]
    );
    let mut m = manifest("dist/echo.wasm");
    m["network"] = json!(["api.example.com"]);
    m["maxProtection"] = json!(2);
    m["settings"] = json!([{"key": "region"}]);
    m["secrets"] = json!(["TOKEN"]);
    assert!(runtime_problems(&m).is_empty());
}

#[test]
fn explicit_null_runtime_and_entry_are_field_errors_not_absent() {
    // zod's `.optional()` accepts a missing field but refuses `null`.
    let mut m = manifest("echo.wasm");
    m["runtime"] = Value::Null;
    assert_eq!(PluginRuntime::of(&m), None);
    assert_eq!(
        runtime_problems(&m),
        ["Invalid option: expected one of \"package\"|\"in-process\"|\"wasm\""]
    );
    m.as_object_mut().unwrap().remove("runtime");
    assert_eq!(PluginRuntime::of(&m), Some(PluginRuntime::Package));

    for runtime in ["package", "in-process", "wasm"] {
        let mut m = manifest("echo.wasm");
        m["runtime"] = json!(runtime);
        m["entry"] = Value::Null;
        assert_eq!(
            runtime_problems(&m),
            ["Invalid input: expected string, received null"],
            "{runtime}"
        );
    }
}

#[test]
fn unicode_length_counts_code_points_before_reporting_path_shape() {
    for (count, too_long) in [(147, false), (295, false), (296, true)] {
        let entry = format!("{}.wasm", "😀".repeat(count));
        let problems = runtime_problems(&manifest(&entry));
        assert_eq!(problems.len(), if too_long { 2 } else { 1 });
        if too_long {
            assert_eq!(
                problems[0],
                "Too big: expected string to have <=300 characters"
            );
        }
        assert!(
            problems
                .last()
                .unwrap()
                .starts_with("entry: a relative path")
        );
    }
}

#[test]
fn invalid_runtime_keeps_entry_problems_but_skips_cross_field_checks() {
    let mut m = manifest("../echo.wasm");
    m["runtime"] = json!("deno");
    m.as_object_mut().unwrap().remove("tools");
    let problems = runtime_problems(&m);
    assert_eq!(problems.len(), 3);
    assert_eq!(
        problems[0],
        "Invalid option: expected one of \"package\"|\"in-process\"|\"wasm\""
    );
    assert!(problems[1].starts_with("entry: a relative path"));
    assert_eq!(problems[2], "entry: no . or .. segments");
    m["entry"] = Value::Null;
    assert_eq!(
        runtime_problems(&m),
        [
            "Invalid option: expected one of \"package\"|\"in-process\"|\"wasm\"",
            "Invalid input: expected string, received null",
        ]
    );
}

#[test]
fn dotfile_component_suffix_stays_independent_of_path_shape() {
    for entry in [".wasm", "dir/.wasm"] {
        let mut m = manifest(entry);
        let problems = runtime_problems(&m);
        // Unsafe path remains refused; its suffix still satisfies wasm refinement.
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("entry: a relative path"));
        m["runtime"] = json!("in-process");
        m["name"] = json!("echo");
        m.as_object_mut().unwrap().remove("tools");
        assert_eq!(
            runtime_problems(&m),
            [
                problems[0].clone(),
                "entry: for runtime \"in-process\" the bundled ES module (.mjs or .js)".to_owned(),
            ]
        );
    }
}

#[test]
fn manifest_validation_benchmark() {
    let m = manifest("dist/echo.wasm");
    let start = Instant::now();
    for _ in 0..10_000 {
        assert!(runtime_problems(std::hint::black_box(&m)).is_empty());
    }
    // Informational measurement, no machine-dependent timing assertion.
    eprintln!("10,000 wasm manifest validations: {:?}", start.elapsed());
}
