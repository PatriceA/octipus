//! Deterministic artifact-engine boundaries; no external services or shared data.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use octipus_artifacts::bundler;
use octipus_artifacts::pipeline::resolve_widget_tags;
use octipus_artifacts::toolbox::collectors::{Collected, dispatch, needs_agent_runtime};
use octipus_artifacts::toolbox::{Params, run_export, run_transform, run_widget};
use serde_json::{Value, json};

fn params(value: Value) -> Params {
    match value {
        Value::Object(params) => params,
        other => panic!("expected parameter object, got {other}"),
    }
}

#[test]
fn bundle_versions_remain_isolated_and_rebuild_deterministically() {
    let root = tempfile::tempdir().unwrap();
    let source = "document.title = 'Grüße 😀'; // trailing comment";
    let first = bundler::build_and_store(root.path(), "board", "v1", source).unwrap();
    let original = std::fs::read(&first.path).unwrap();
    let second =
        bundler::build_and_store(root.path(), "board", "v2", "document.title = 'new';").unwrap();
    assert_ne!(first.path, second.path);
    assert_eq!(std::fs::read(&first.path).unwrap(), original);
    let rebuilt = bundler::build_and_store(root.path(), "board", "v1", source).unwrap();
    assert_eq!(rebuilt, first);
    assert_eq!(std::fs::read(&rebuilt.path).unwrap(), original);
    assert_eq!(
        std::fs::read_to_string(root.path().join("board/v1/entry.js")).unwrap(),
        source
    );
    assert!(bundler::build("").is_ok());
    assert!(bundler::build("// comment only").is_ok());
}

#[test]
fn bundle_io_failure_returns_error_without_replacing_existing_file() {
    let root = tempfile::tempdir().unwrap();
    let blocker = root.path().join("file");
    std::fs::write(&blocker, b"keep").unwrap();
    assert!(bundler::build_and_store(&blocker, "board", "v1", "window.x = 1;").is_err());
    assert_eq!(std::fs::read(&blocker).unwrap(), b"keep");
    for source in ["import 'x';", "import('x');", "require('x');"] {
        assert_eq!(
            bundler::build(source).unwrap_err(),
            "bundler: import not allowed: x"
        );
    }
    assert!(
        bundler::build("function (")
            .unwrap_err()
            .starts_with("bundler: build failed: ")
    );
}

#[tokio::test]
async fn every_http_collector_propagates_egress_refusal_before_network() {
    let denied =
        |url: &str, _: Option<&[std::net::IpAddr]>| Err(format!("test policy refused {url}"));
    for (tool, extra) in [
        ("art_collect_http_json", json!({})),
        ("art_collect_http_text", json!({})),
        ("art_collect_rss", json!({})),
        (
            "art_collect_html_scrape",
            json!({"row": "li", "fields": {"title": "a"}}),
        ),
    ] {
        let mut input = extra;
        input["url"] = json!("https://collector.invalid/data");
        assert_eq!(
            dispatch(tool, &input, &denied).await.unwrap_err(),
            "test policy refused https://collector.invalid/data",
            "{tool}"
        );
    }
}

#[tokio::test]
async fn collector_runtime_boundary_agrees_with_dispatch_for_falsy_params() {
    let pass = |_: &str, _: Option<&[std::net::IpAddr]>| Ok(());
    for falsy in [Value::Null, json!(false), json!(0), json!("")] {
        for (tool, input) in [
            ("art_collect_octipus_tool", json!({"tool": falsy})),
            ("art_collect_mcp", json!({"server": "s", "tool": falsy})),
            ("art_collect_mcp", json!({"server": falsy, "tool": "t"})),
        ] {
            assert!(!needs_agent_runtime(tool, &input));
            assert!(
                dispatch(tool, &input, &pass).await.is_err(),
                "{tool}: {input}"
            );
        }
    }
    for (tool, input) in [
        ("art_collect_octipus_tool", json!({"tool": "notes__list"})),
        (
            "art_collect_mcp",
            json!({"server": "fixture", "tool": "list"}),
        ),
    ] {
        assert!(needs_agent_runtime(tool, &input));
        assert_eq!(
            dispatch(tool, &input, &pass).await.unwrap(),
            Collected::NeedsAgentRuntime
        );
    }
}

#[test]
fn transform_widget_and_export_share_values_without_mutating_input() {
    let rows = json!([{"name": "one", "n": 1}, {"name": "two, quoted", "n": 2}]);
    let original = rows.clone();
    let transformed = run_transform(
        "art_transform_top_n",
        &params(json!({"n": 1})),
        Some(&rows),
        None,
    )
    .unwrap()
    .unwrap();
    let widget = run_widget(
        "art_widget_table",
        &params(json!({"rows": transformed, "columns": ["name", "n"]})),
    )
    .unwrap();
    let html = resolve_widget_tags(
        "<x-widget id='rows'/><x-widget id=\"unknown\"/>",
        &[("rows".into(), widget.html)],
    );
    assert!(html.contains("one"));
    assert!(!html.contains("two, quoted"));
    assert!(html.ends_with("<x-widget id=\"unknown\"/>"));
    let export = run_export(
        "art_export_csv",
        &params(json!({"rows": transformed, "columns": ["name", "n"]})),
    )
    .unwrap()
    .unwrap();
    assert_eq!(export.body, "name,n\r\none,1\r\n");
    assert_eq!(rows, original);
    assert!(
        run_transform(
            "art_transform_top_n",
            &params(json!({"n": 1})),
            Some(&Value::Null),
            None
        )
        .is_err()
    );
}

#[test]
fn export_flow_benchmark_reports_time_without_flaky_latency_threshold() {
    let rows = json!(
        (0..100)
            .map(|i| json!({"name": format!("row-{i}"), "n": i}))
            .collect::<Vec<_>>()
    );
    let input = params(json!({"rows": rows, "columns": ["name", "n"]}));
    let started = std::time::Instant::now();
    for _ in 0..100 {
        let export = run_export("art_export_csv", &input).unwrap().unwrap();
        assert_eq!(export.body.lines().count(), 101);
        assert!(export.body.ends_with("row-99,99\r\n"));
    }
    eprintln!("100 CSV exports × 100 rows: {:?}", started.elapsed());
}
