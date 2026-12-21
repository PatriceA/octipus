//! Toolbox parity: the same ops over two identically seeded databases, one
//! run by Node's src/core/artifacts (tests/toolbox-peer.ts), one by this
//! crate's [`octipus_artifacts::toolbox`] and [`octipus_artifacts::pipeline`].
//! Covered: every transform, widget and exporter (edge inputs included),
//! collector dispatch up to the network (registry, parameters, SSRF guard),
//! the data bus with failing transforms, widget rendering into a template
//! and the default layout, the embed body and stylesheet, and export runs.
//! `fixtures/toolbox.json` is Node's answer, recorded with
//! `RECORD_TOOLBOX_FIXTURE=1`; it keeps the check alive once src/ is gone.
//!
//! The bundler's bytes differ from esbuild's by decision (item 5d1366fd):
//! [`bundles_behave_like_esbuild`] runs both bundles of each source in a
//! Node `vm` and compares what they did instead.
//! Known deviation (not seeded): `art_transform_diff` with `omitUnchanged`
//! keeps an `unchanged: undefined` property in Node, which only a `json_tree`
//! widget of the whole result shows; here the key is absent.
//! Needs Docker and, for the live comparisons, the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;

use common::{Pg, node_command, repo_root};
use octipus_artifacts::pipeline::{ExportRun, build_data_bus, render_embed, run_export};
use octipus_artifacts::toolbox::collectors::{Collected, dispatch};
use octipus_artifacts::toolbox::{Params, run_export as export_tool, run_transform, run_widget};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const W1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
/// Widgets, transforms and exports; no version (default layout).
const E1: &str = "e1000000-0000-4000-8000-000000000001";
/// A version template with `<x-widget>` placeholders and its own CSS.
const E2: &str = "e2000000-0000-4000-8000-000000000002";
/// Nothing attached: the type's built-in template.
const E3: &str = "e3000000-0000-4000-8000-000000000003";
const V2: &str = "f2000000-0000-4000-8000-000000000002";

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/toolbox.json")
}

#[allow(clippy::too_many_lines)]
async fn seeded() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    let issues_old = json!([
        {"id": 1, "title": "Crash on save", "state": "open", "n": 5, "labels": [{"name": "bug"}]},
        {"id": 2, "title": "Docs typo", "state": "closed", "n": 1, "labels": [{"name": "docs"}]},
        {"id": 3, "title": "Slow list", "state": "open", "n": 3, "labels": []}
    ]);
    let issues = json!([
        {"id": 1, "title": "Crash on save", "state": "open", "n": 5, "labels": [{"name": "bug"}, {"name": "ui"}]},
        {"id": 3, "title": "Slow list", "state": "open", "n": 3.5, "labels": [{"name": "perf"}]},
        {"id": 4, "title": "Add <export> & more", "state": "open", "n": 8, "labels": [{"name": "bug"}]},
        {"id": 5, "title": "Login, \"quoted\"", "state": "closed", "n": 2, "labels": [{"name": "Bug"}, {"name": "auth"}]}
    ]);
    let news = json!({"items": [
        {"title": "Release 2.0", "link": "https://e.test/r?a=1&b=2", "pubDate": "Mon, 07 Dec 2026", "summary": "Big <b>one</b>"},
        {"title": "No link", "link": "", "pubDate": null, "summary": ""}
    ]});
    let q = |v: &Value| v.to_string().replace('\'', "''");
    let setup = format!(
        "INSERT INTO users (id, username, email) VALUES ('{U1}', 'u1', 'u1@example.test');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W1}', '{U1}', 'personal', 'P', 'p', '/w/p');
         INSERT INTO artifacts (id, slug, workspace_id, created_by_user_id, title, type, visibility) VALUES
           ('{E1}', 'board', '{W1}', '{U1}', 'Board <1>', 'dashboard', 'workspace'),
           ('{E2}', 'page', '{W1}', '{U1}', 'Page', 'html', 'workspace'),
           ('{E3}', 'feed', '{W1}', '{U1}', 'Feed', 'news', 'workspace');
         INSERT INTO artifact_versions (id, artifact_id, html_template, css, schema_json, change_summary, created_by_user_id) VALUES
           ('{V2}', '{E2}', '<h1>{{{{title}}}}</h1><x-widget id=\"kpi\"/><p>{{{{data.issues.0.title}}}}</p><x-widget id=''md''></x-widget><x-widget id=\"none\"/>', '.mine{{color:red}}', '{{}}', 'v', '{U1}');
         UPDATE artifacts SET current_version_id = '{V2}' WHERE id = '{E2}';
         INSERT INTO artifact_data_sources (id, artifact_id, name, kind, principal_id) VALUES
           ('d1000000-0000-4000-8000-000000000001', '{E1}', 'issues', 'http', '{U1}'),
           ('d2000000-0000-4000-8000-000000000002', '{E1}', 'news', 'rss', '{U1}'),
           ('d3000000-0000-4000-8000-000000000003', '{E1}', 'empty', 'http', '{U1}'),
           ('d4000000-0000-4000-8000-000000000004', '{E2}', 'issues', 'http', '{U1}'),
           ('d5000000-0000-4000-8000-000000000005', '{E3}', 'feed', 'rss', '{U1}');
         INSERT INTO artifact_data_snapshots (source_id, payload_json, captured_at) VALUES
           ('d1000000-0000-4000-8000-000000000001', '{old}', '2026-01-01'),
           ('d1000000-0000-4000-8000-000000000001', '{issues}', '2026-01-02'),
           ('d2000000-0000-4000-8000-000000000002', '{news}', '2026-01-02'),
           ('d4000000-0000-4000-8000-000000000004', '{issues}', '2026-01-02'),
           ('d5000000-0000-4000-8000-000000000005', '{news}', '2026-01-02');
         INSERT INTO artifact_transforms (artifact_id, name, tool_id, input_name, params_json, position) VALUES
           ('{E1}', 'open', 'art_transform_filter', 'issues', '{{\"where\":{{\"field\":\"state\",\"op\":\"eq\",\"value\":\"open\"}}}}', 0),
           ('{E1}', 'ranked', 'art_transform_sort', 'open', '{{\"by\":\"n\",\"dir\":\"desc\"}}', 1),
           ('{E1}', 'top', 'art_transform_top_n', 'ranked', '{{\"n\":2}}', 2),
           ('{E1}', 'labels', 'art_transform_group_count', 'issues', '{{\"by\":\"labels[].name\"}}', 3),
           ('{E1}', 'delta', 'art_transform_diff', 'issues', '{{}}', 4),
           ('{E1}', 'first', 'art_transform_jsonpath', 'issues', '{{\"path\":\"0.title\"}}', 5),
           ('{E1}', 'nothing', 'art_transform_jsonpath', 'issues', '{{\"path\":\"9.title\"}}', 6),
           ('{E1}', 'ghost', 'art_transform_nope', 'issues', '{{}}', 7),
           ('{E1}', 'orphan', 'art_transform_sort', 'missing', '{{\"by\":\"x\"}}', 8),
           ('{E1}', 'wrongfam', 'art_widget_table', 'issues', '{{}}', 9),
           ('{E1}', 'broken', 'art_transform_sort', 'first', '{{\"by\":\"x\"}}', 10),
           ('{E1}', 'empty', 'art_transform_top_n', 'issues', '{{\"n\":1}}', 11);
         INSERT INTO artifact_widgets (artifact_id, slot, tool_id, bind_json, params_json, position) VALUES
           ('{E1}', 'top_table', 'art_widget_table', '{{\"rows\":\"top\"}}', '{{\"columns\":[\"id\",\"title\",\"labels.0.name\"],\"span\":2}}', 0),
           ('{E1}', 'news', 'art_widget_list', '{{\"items\":\"news.items\"}}', '{{}}', 1),
           ('{E1}', 'kpi', 'art_widget_kpi_card', '{{\"value\":\"labels.0.count\",\"delta\":\"first\"}}', '{{\"label\":\"Top label\",\"precision\":2,\"span\":\"3\"}}', 2),
           ('{E1}', 'bars', 'art_widget_bar_chart', '{{\"data\":\"labels\"}}', '{{}}', 3),
           ('{E1}', 'pie', 'art_widget_pie_chart', '{{\"data\":\"labels\"}}', '{{\"span\":9}}', 4),
           ('{E1}', 'heat', 'art_widget_heatmap', '{{}}', '{{\"data\":[{{\"x\":\"w10\",\"y\":\"b\",\"v\":3}},{{\"x\":\"w9\",\"y\":\"a\",\"v\":1}},{{\"x\":\"w9\",\"y\":\"b\",\"v\":0.5}}]}}', 5),
           ('{E1}', 'md', 'art_widget_markdown', '{{}}', '{{\"text\":\"## Notes\\n- **bold** and `code`\\n- [link](https://e.test)\"}}', 6),
           ('{E1}', 'diagram', 'art_widget_mermaid', '{{\"source\":\"missing.path\"}}', '{{}}', 7),
           ('{E1}', 'tree', 'art_widget_json_tree', '{{\"data\":\"delta\"}}', '{{\"expandDepth\":2}}', 8),
           ('{E1}', 'unknown', 'art_widget_nope', '{{}}', '{{}}', 9),
           ('{E1}', 'wrong', 'art_export_csv', '{{}}', '{{}}', 10),
           ('{E1}', 'odd slot', 'art_widget_markdown', '{{}}', '{{\"text\":\"spaced\"}}', 11),
           ('{E2}', 'kpi', 'art_widget_kpi_card', '{{\"value\":\"issues.2.n\"}}', '{{\"unit\":\"pts\"}}', 0),
           ('{E2}', 'md', 'art_widget_markdown', '{{\"text\":\"issues.3.title\"}}', '{{}}', 1);
         INSERT INTO artifact_exports (artifact_id, export_id, tool_id, bind_json, params_json) VALUES
           ('{E1}', 'csv', 'art_export_csv', '{{\"rows\":\"issues\"}}', '{{\"columns\":[\"id\",\"title\",\"labels\"],\"filename\":\"issues.CSV\"}}'),
           ('{E1}', 'json', 'art_export_json', '{{\"data\":\"labels\"}}', '{{\"indent\":4}}'),
           ('{E1}', 'md', 'art_export_markdown', '{{\"rows\":\"top\"}}', '{{\"title\":\"Top issues\"}}'),
           ('{E1}', 'nodata', 'art_export_json', '{{\"data\":\"nothing\"}}', '{{}}'),
           ('{E1}', 'badrows', 'art_export_csv', '{{\"rows\":\"first\"}}', '{{}}'),
           ('{E1}', 'notool', 'art_widget_table', '{{}}', '{{}}');",
        old = q(&issues_old),
        issues = q(&issues),
        news = q(&news),
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(setup))
        .execute(&pool)
        .await
        .unwrap();
    (pg, pool)
}

/// The ops, in the peer's format.
#[allow(clippy::too_many_lines)]
fn ops() -> Vec<Value> {
    let rows = json!([
        {"id": 1, "s": "open", "n": 3, "t": "a bug", "tags": ["x"]},
        {"id": 2, "s": "closed", "n": 1.5},
        {"id": 3, "n": 10, "t": "Bug"},
        {"id": "4", "s": "open", "n": -2, "t": "item10"},
        {"id": 5, "s": "open", "t": "item9"},
        null,
        "loose"
    ]);
    let mut ops = vec![];
    let t = |id: &str, params: Value, input: Value| json!({"fn": "transform", "id": id, "params": params, "input": input});
    for (id, params) in [
        (
            "art_transform_filter",
            json!({"where": {"field": "s", "op": "eq", "value": "open"}}),
        ),
        (
            "art_transform_filter",
            json!({"where": {"field": "s", "op": "neq", "value": "open"}}),
        ),
        (
            "art_transform_filter",
            json!({"where": {"field": "s", "op": "eq"}}),
        ),
        (
            "art_transform_filter",
            json!({"where": {"field": "n", "op": "gt", "value": 1.5}}),
        ),
        (
            "art_transform_filter",
            json!({"where": {"field": "n", "op": "lt", "value": "5"}}),
        ),
        (
            "art_transform_filter",
            json!({"where": {"field": "id", "op": "in", "value": [1, "4", 9]}}),
        ),
        (
            "art_transform_filter",
            json!({"where": {"field": "t", "op": "contains", "value": "bug"}}),
        ),
        (
            "art_transform_filter",
            json!({"where": {"field": "tags", "op": "eq", "value": ["x"]}}),
        ),
        (
            "art_transform_filter",
            json!({"where": {"field": "s", "op": "like"}}),
        ),
        ("art_transform_filter", json!({"where": {"field": "s"}})),
        ("art_transform_filter", json!({"where": "s"})),
        ("art_transform_sort", json!({"by": "n"})),
        ("art_transform_sort", json!({"by": "n", "dir": "desc"})),
        ("art_transform_sort", json!({"by": "t"})),
        ("art_transform_sort", json!({"by": "t", "dir": "desc"})),
        ("art_transform_sort", json!({"by": ""})),
        ("art_transform_top_n", json!({"n": 2.9})),
        ("art_transform_top_n", json!({"n": 0.5})),
        ("art_transform_top_n", json!({"n": "2"})),
        ("art_transform_jsonpath", json!({"path": "0.t"})),
        ("art_transform_jsonpath", json!({"path": "0.nope"})),
        ("art_transform_jsonpath", json!({"path": ""})),
        ("art_transform_group_count", json!({"by": "s"})),
        (
            "art_transform_group_count",
            json!({"by": "tags[]", "top": 1}),
        ),
        ("art_transform_group_count", json!({"by": "t"})),
        ("art_transform_diff", json!({})),
    ] {
        ops.push(t(id, params, rows.clone()));
    }
    ops.push(t(
        "art_transform_sort",
        json!({"by": "n"}),
        json!({"not": "array"}),
    ));
    ops.push(t("art_transform_group_count", json!({"by": "k"}), json!([{"k": "b"}, {"k": "a"}, {"k": "B"}, {"k": "_"}, {"k": 2}, {"k": "10"}, {"k": "9"}, {"k": "é"}, {"k": "e"}, {"k": "f"}])));
    ops.push(json!({"fn": "transform", "id": "art_transform_diff", "params": {"key": "id"},
        "input": [{"id": 1, "v": "a"}, {"id": 2, "v": "B"}, {"id": 4}, {"id": 4, "v": "dup"}, {"v": "keyless"}, {"id": {"o": 1}, "v": 1}],
        "previous": [{"id": 1, "v": "a"}, {"id": 2, "v": "b"}, {"id": 3}, {"id": {"o": 1}, "v": 1}]}));
    ops.push(json!({"fn": "transform", "id": "art_transform_diff", "params": {"key": "meta.id", "omitUnchanged": 1},
        "input": [{"meta": {"id": "x"}, "v": 1}, {"meta": {"id": "y"}, "v": 2}],
        "previous": [{"meta": {"id": "x"}, "v": 1}, {"meta": {"id": "y"}, "v": 3}]}));

    let w = |id: &str, params: Value| json!({"fn": "widget", "id": id, "params": params});
    for (id, params) in [
        (
            "art_widget_table",
            json!({"rows": [{"first_name": "A<b>", "n": 1.5, "o": {"k": 1}, "l": [1, null, 2]}, {"n": null}]}),
        ),
        (
            "art_widget_table",
            json!({"rows": [{"a": 1}], "columns": ["a", "b.c", "x.0.y_z"], "columnLabels": {"a": "Á & B", "b.c": 7}}),
        ),
        ("art_widget_table", json!({"rows": [], "emptyText": 42})),
        ("art_widget_table", json!({"rows": "x"})),
        (
            "art_widget_list",
            json!({"items": [{"title": "T<", "link": "https://e.test/?a=1&b=\"2\"", "summary": "S", "pubDate": 0}, {"title": 5}]}),
        ),
        (
            "art_widget_list",
            json!({"items": [{"h": "H", "u": "/u", "d": "D"}], "titlePath": "h", "linkPath": "u", "summaryPath": "d", "metaPath": "zz"}),
        ),
        ("art_widget_list", json!({"items": []})),
        ("art_widget_kpi_card", json!({"value": 1234.5})),
        (
            "art_widget_kpi_card",
            json!({"value": "2.345", "precision": 2, "unit": "%", "delta": "+4", "label": "Rate"}),
        ),
        ("art_widget_kpi_card", json!({"value": "n/a", "delta": -3})),
        ("art_widget_kpi_card", json!({"value": 0.5, "precision": 0})),
        (
            "art_widget_kpi_card",
            json!({"value": 1.005, "precision": 2}),
        ),
        ("art_widget_kpi_card", json!({"value": 1, "precision": 101})),
        ("art_widget_kpi_card", json!({"value": null, "delta": ""})),
        (
            "art_widget_json_tree",
            json!({"data": {"s": "x<", "n": 1e21, "b": false, "z": null, "a": [], "o": {}, "2": [1, [2]]}, "expandDepth": 1}),
        ),
        ("art_widget_json_tree", json!({})),
        (
            "art_widget_mermaid",
            json!({"source": "graph TD\n  A-->B & C", "caption": "<cap>"}),
        ),
        ("art_widget_mermaid", json!({"source": "  "})),
        (
            "art_widget_markdown",
            json!({"text": "# Title *x*\r\n\n- one\n* two **b**\n```\nlet a = <b>;\n```\n### [ok](mailto:a@b.c) [no](ftp://x) `c` *i*\n```\nunclosed"}),
        ),
        ("art_widget_markdown", json!({"text": 42})),
        (
            "art_widget_bar_chart",
            json!({"data": [{"key": "a", "value": 3}, {"name": "b", "count": "7"}, {"label": "c", "value": -1}, {"key": "", "value": 9}, {"key": "z"}, "x", null]}),
        ),
        (
            "art_widget_bar_chart",
            json!({"data": [{"key": "a", "hits": 0.4}], "valueKey": "hits"}),
        ),
        ("art_widget_bar_chart", json!({"data": []})),
        (
            "art_widget_pie_chart",
            json!({"data": [{"key": "a", "value": 1}, {"key": "b", "value": 2}, {"key": "c", "value": 3.3}, {"key": "neg", "value": -1}]}),
        ),
        (
            "art_widget_pie_chart",
            json!({"data": [{"key": "only", "value": 5}], "style": "pie"}),
        ),
        (
            "art_widget_pie_chart",
            json!({"data": [{"key": "big", "value": 9}, {"key": "small", "value": 1}], "style": "pie"}),
        ),
        (
            "art_widget_pie_chart",
            json!({"data": [{"key": "z", "value": 0}]}),
        ),
        (
            "art_widget_heatmap",
            json!({"data": [{"x": "Mon", "y": "h10", "v": 2}, {"x": "Tue", "y": "h9", "v": 8}, {"x": "Mon", "y": "h9", "v": "3"}, {"x": "", "y": "h1", "v": 1}, {"x": "Mon", "y": "h10", "v": 0.25}]}),
        ),
        (
            "art_widget_heatmap",
            json!({"data": [{"a": "1", "b": "2", "c": 3}], "xKey": "a", "yKey": "b", "valueKey": "c"}),
        ),
    ] {
        ops.push(w(id, params));
    }

    let e = |id: &str, params: Value| json!({"fn": "export", "id": id, "params": params});
    for (id, params) in [
        (
            "art_export_csv",
            json!({"rows": [{"a": "x,y", "b": "q\"r", "c": {"k": [1]}}, {"a": 1e21, "b": true}, null, [9]], "filename": "out.csv"}),
        ),
        (
            "art_export_csv",
            json!({"rows": [{"a": 1}], "columns": ["b", "a"]}),
        ),
        ("art_export_csv", json!({"rows": []})),
        ("art_export_csv", json!({"rows": {"a": 1}})),
        ("art_export_csv", json!({"rows": [[1, 2]]})),
        ("art_export_csv", json!({"rows": [{"a": 1}], "filename": 7})),
        (
            "art_export_json",
            json!({"data": {"b": [1, {"c": null}], "1": "one", "a": []}, "filename": "x.JSON"}),
        ),
        ("art_export_json", json!({"data": [1, 2], "indent": 0})),
        ("art_export_json", json!({"data": "s", "indent": 20})),
        ("art_export_json", json!({"data": {"a": 1}, "indent": 2.7})),
        ("art_export_json", json!({})),
        (
            "art_export_markdown",
            json!({"rows": [{"a": "p|q\\r", "b": "l1\nl2"}, {"a": null, "b": 3}], "title": "My <T>"}),
        ),
        (
            "art_export_markdown",
            json!({"rows": [], "filename": "notes.md"}),
        ),
        ("art_export_markdown", json!({"rows": [5]})),
    ] {
        ops.push(e(id, params));
    }

    let c = |id: &str, params: Value| json!({"fn": "collect", "id": id, "params": params});
    for (id, params) in [
        ("art_collect_nope", json!({})),
        ("art_widget_table", json!({})),
        ("art_collect_http_json", json!({})),
        (
            "art_collect_http_json",
            json!({"url": "http://127.0.0.1:9/x"}),
        ),
        (
            "art_collect_http_json",
            json!({"url": "http://10.0.0.1/x", "headers": {"x": "{{secret:k}}"}}),
        ),
        (
            "art_collect_http_text",
            json!({"url": "file:///etc/passwd"}),
        ),
        ("art_collect_rss", json!({"url": "http://localhost/feed"})),
        ("art_collect_rss", json!({})),
        ("art_collect_html_scrape", json!({"url": "https://e.test"})),
        (
            "art_collect_html_scrape",
            json!({"url": "https://e.test", "row": "li"}),
        ),
        (
            "art_collect_html_scrape",
            json!({"url": "http://192.168.1.1/", "row": "li", "fields": {"t": "a"}}),
        ),
        ("art_collect_mcp", json!({"server": "s"})),
        ("art_collect_octipus_tool", json!({})),
    ] {
        ops.push(c(id, params));
    }

    for a in [E1, E2, E3] {
        ops.push(json!({"fn": "bus", "artifactId": a}));
        ops.push(json!({"fn": "embed", "artifactId": a}));
    }
    for x in [
        "csv", "json", "md", "nodata", "badrows", "notool", "missing",
    ] {
        ops.push(json!({"fn": "exportRun", "artifactId": E1, "exportId": x}));
    }
    for source in [
        "document.title = 'ok';",
        "import x from 'y'",
        "const a = require(\"fs\")",
        "let = ;",
        "export const a = 1;",
    ] {
        ops.push(json!({"fn": "bundleCheck", "source": source}));
    }
    ops
}

fn s<'a>(op: &'a Value, k: &str) -> &'a str {
    op[k].as_str().unwrap_or("")
}

fn params(op: &Value) -> Params {
    op["params"].as_object().cloned().unwrap_or_default()
}

#[allow(clippy::needless_pass_by_value)] // used as `map_err(err)`
fn err(e: String) -> Value {
    json!({ "error": e })
}

async fn rust(db: &PgPool, op: &Value) -> Value {
    match s(op, "fn") {
        "transform" => match run_transform(
            s(op, "id"),
            &params(op),
            op.get("input"),
            op.get("previous"),
        ) {
            Ok(Some(v)) => json!({ "value": v }),
            Ok(None) => json!({ "undefined": true }),
            Err(e) => err(e),
        },
        "widget" => match run_widget(s(op, "id"), &params(op)) {
            Ok(o) => {
                let mut m = Map::new();
                m.insert("html".into(), o.html.into());
                if let Some(css) = o.css {
                    m.insert("css".into(), css.into());
                }
                Value::Object(m)
            }
            Err(e) => err(e),
        },
        "export" => match export_tool(s(op, "id"), &params(op)) {
            Ok(Some(o)) => {
                json!({ "filename": o.filename, "contentType": o.content_type, "body": o.body })
            }
            Ok(None) => json!({ "noBody": true }),
            Err(e) => err(e),
        },
        "collect" => match dispatch(s(op, "id"), &op["params"], &|_, _| Ok(())).await {
            Ok(Collected::Payload(v)) => json!({ "value": v }),
            Ok(Collected::NeedsAgentRuntime) => err("needs the agent runtime".into()),
            Err(e) => err(e),
        },
        "bus" => {
            let bus = build_data_bus(db, s(op, "artifactId")).await.unwrap();
            let errors: Map<String, Value> = bus
                .errors
                .iter()
                .map(|(k, v)| (k.clone(), v.clone().into()))
                .collect();
            json!({ "data": bus.data(), "errors": errors })
        }
        "embed" => {
            let id = s(op, "artifactId");
            let a = octipus_artifacts::repository::get_by_id(db, id)
                .await
                .unwrap()
                .unwrap();
            let v = match &a.current_version_id {
                Some(v) => octipus_artifacts::repository::get_version(db, v)
                    .await
                    .unwrap(),
                None => None,
            };
            let r = render_embed(
                db,
                id,
                &a.kind,
                &a.title,
                v.as_ref()
                    .map(|v| (v.html_template.as_str(), v.css.as_str())),
            )
            .await
            .unwrap();
            let body = r.body.map_or_else(|e| err(e.to_string()), Value::String);
            json!({ "body": body, "css": r.css })
        }
        "exportRun" => match run_export(db, s(op, "artifactId"), s(op, "exportId"))
            .await
            .unwrap()
        {
            ExportRun::NotFound => json!({ "status": 404 }),
            ExportRun::UnknownTool => {
                json!({ "status": 500, "text": "Export tool not registered" })
            }
            ExportRun::Failed(_) => json!({ "status": 500, "text": "Export failed" }),
            ExportRun::Done(o) => {
                json!({ "status": 200, "filename": o.filename, "contentType": o.content_type, "body": o.body })
            }
        },
        "bundleCheck" => match octipus_artifacts::bundler::build(s(op, "source")) {
            Ok(_) => json!({ "ok": true }),
            Err(e) if e.starts_with("bundler: build failed: ") => {
                err("bundler: build failed".into())
            }
            Err(e) => err(e),
        },
        other => panic!("unknown op {other}"),
    }
}

/// Numbers as f64 (Node's JSON prints `2` where serde may hold `2.0`).
fn normalise(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), normalise(x))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(normalise).collect()),
        Value::Number(n) => json!(n.as_f64().unwrap()),
        other => other.clone(),
    }
}

fn node(pg: &Pg, ops: &[Value]) -> Value {
    let out = node_command(
        &pg.url,
        &repo_root().join("rust/crates/octipus-artifacts/tests/toolbox-peer.ts"),
    )
    .arg(Value::Array(ops.to_vec()).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "toolbox peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust_answer(ops: &[Value]) -> Value {
    let (_pg, db) = seeded().await;
    let mut out = vec![];
    for op in ops {
        out.push(rust(&db, op).await);
    }
    normalise(&json!({ "out": out }))
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/toolbox.json (record with RECORD_TOOLBOX_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn first_diff(a: &Value, b: &Value, path: &str) -> Option<String> {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => x
            .iter()
            .zip(y)
            .enumerate()
            .find_map(|(i, (p, q))| first_diff(p, q, &format!("{path}/{i}"))),
        (Value::Object(x), Value::Object(y)) if x.len() == y.len() => {
            x.iter().find_map(|(k, p)| {
                y.get(k).map_or(Some(format!("{path}/{k} missing")), |q| {
                    first_diff(p, q, &format!("{path}/{k}"))
                })
            })
        }
        _ if a == b => None,
        _ => Some(format!("{path}: rust {a} vs node {b}")),
    }
}

fn assert_same(got: &Value, want: &Value, ops: &[Value], what: &str) {
    let (g, w) = (
        got["out"].as_array().unwrap(),
        want["out"].as_array().unwrap(),
    );
    assert_eq!(g.len(), w.len(), "op count differs from {what}");
    let diffs: Vec<String> = g
        .iter()
        .zip(w)
        .enumerate()
        .filter_map(|(i, (x, y))| first_diff(x, y, "").map(|d| format!("op {i} {}: {d}", ops[i])))
        .collect();
    assert!(
        diffs.is_empty(),
        "{} ops differ from {what}:\n{}",
        diffs.len(),
        diffs.join("\n")
    );
}

/// Node and Rust on twin databases give the same answers; Node's answer is
/// still the recorded fixture.
#[tokio::test]
async fn rust_toolbox_like_node() {
    let ops = ops();
    let from_node = {
        let (pg, _db) = seeded().await;
        normalise(&node(&pg, &ops))
    };
    let got = rust_answer(&ops).await;
    if std::env::var_os("RECORD_TOOLBOX_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_same(&got, &from_node, &ops, "Node");
    assert_eq!(
        from_node,
        recorded(),
        "Node's answer moved away from the recorded fixture"
    );
}

/// Rust alone against the recorded Node answer (survives the removal of src/).
#[tokio::test]
async fn rust_toolbox_like_the_recorded_fixture() {
    let ops = ops();
    assert_same(
        &rust_answer(&ops).await,
        &recorded(),
        &ops,
        "the recorded fixture",
    );
}

/// The same scripts, bundled by esbuild and by [`octipus_artifacts::bundler`],
/// do the same when run (Node's `vm`, a document-less global).
#[tokio::test]
async fn bundles_behave_like_esbuild() {
    let sources = [
        "document.title = 'hello ' + [1, 2, 3].map((n) => n * 2).join('-');",
        "function add(a, b) { return a + b }\nout.push(add(2, 3)); window.x = typeof add; // trailing comment",
        "const o = { a: 1, ...{ b: 2 } }; for (const [k, v] of Object.entries(o)) out.push(k + v);\nclass C { #p = 4; get p() { return this.#p } } out.push(new C().p);",
        "var counter = 0; function inc() { counter++ } inc(); inc(); out.push(counter, typeof inc);",
        "try { null.x } catch (e) { out.push(e instanceof TypeError) } label: for (;;) { break label }",
        "out.push(`t${1 + 1}`, 0.1 + 0.2, 2 ** 10, /a+/.test('caa'), 'x'.padStart(3, '-'));",
        "export const answer = 6; document.title = String(answer);",
        "const answer = 6; export { answer }; document.title = String(answer);",
        "export default (out.push('default effect'), 6);",
        "export default function answer() { return 6; } document.title = String(answer());",
        "export default class Answer { static value = 6; } document.title = String(Answer.value);",
        "export default class { static { out.push('class effect'); } };",
        "const text = 'export const x = 1'; /* export default 1; */ out.push(text);",
        // Script vs module semantics: top-level `this`, CommonJS bindings, `return`.
        "out.push(this === window ? 'window' : typeof this, JSON.stringify(this));",
        "this.a = 1; out.push(typeof module, typeof exports, exports.a); (() => out.push(this.a))();",
        "module.exports = 5; out.push(typeof module, module.exports); function f() { return this === window } out.push(f());",
        "export const k = 1; out.push(this === undefined, (() => this)() === undefined, typeof window);",
        "out.push(1); if (out.length) return; out.push(2);",
        "const module = { id: 'own' }; out.push(module.id, typeof exports, this === window);",
        // A computed class key is evaluated in the enclosing scope (outer `this`).
        "this.k = 'm'; class C { [this.k]() { return this === c } [(() => this.k + 2)()] = 1; static [this.k + 's'] = typeof this } const c = new C(); out.push(c.m(), c.m2, C.ms, Object.keys(exports));",
        "export const v = 1; class C { [String(this)]() { return 1 } static [typeof this] = this === C } out.push(new C().undefined(), C.undefined);",
        // Class heritage and nested computed keys keep the enclosing lexical scope.
        "this.k = 'outer'; class C extends (() => { out.push(this.k); return class { [this.k]() { return this === c } }; })() {} const c = new C(); out.push(c.outer());",
        "export {}; const C = class extends (out.push(this === undefined), Object) { [(() => String(this))()]() { return this === c } }; const c = new C(); out.push(c.undefined());",
        // Only the key uses outer `this`: fields, static blocks and methods use the class/instance.
        "this.k = 'slot'; class C { [this.k] = () => this; static [this.k] = () => this; static { out.push(this === C); } method() { return this } } const c = new C(); out.push(c.slot() === c, C.slot() === C, c.method() === c);",
        "export {}; class C { [String(this)] = this; static [typeof this] = this; static { out.push(this === C); } } const c = new C(); out.push(c.undefined === c, C.undefined === C);",
        // An ordinary function in a computed key establishes its own `this`.
        "this.k = 'outer'; class C { [(function () { return this.k }).call({ k: 'inner' })]() { return 7 } } out.push(new C().inner(), exports.k);",
        // UTF-8 before edited spans and trailing comments must not shift/suppress the closer.
        "export const label = '雪🦀'; class C { [String(this)]() { return label } } out.push(new C().undefined()); // 終",
    ];
    let cases: Vec<Value> = sources
        .iter()
        .map(|s| json!({ "source": s, "rust": octipus_artifacts::bundler::build(s).unwrap() }))
        .collect();
    let (pg, _db) = seeded().await;
    let out = node(&pg, &[json!({ "fn": "bundles", "cases": cases })]);
    for (i, r) in out["out"][0].as_array().unwrap().iter().enumerate() {
        assert_eq!(
            r["rust"], r["node"],
            "source {i} ({}) behaves differently",
            sources[i]
        );
        assert!(
            r["node"].get("threw").is_none(),
            "source {i} threw in Node: {}",
            r["node"]
        );
    }
}

/// The registry's read side and the validator answer as Node's.
#[tokio::test]
async fn registry_and_validator_like_node() {
    use octipus_artifacts::toolbox::{describe, list, search, validate_pipeline};
    let searches = [
        ("heatmap", 8),
        ("http json", 3),
        ("CHART bar", 8),
        ("", 5),
        ("   ", 50),
        ("export csv markdown", 50),
        ("zzz", 8),
        ("a", 50),
    ];
    let ids: Vec<String> = list()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_owned())
        .chain(["nope".to_owned()])
        .collect();
    let specs = [
        json!({ "sources": [] }),
        json!({}),
        json!({
            "sources": [{ "name": "feed", "toolId": "art_collect_rss", "params": { "url": "https://x.test/rss" }, "refreshSeconds": 60 }],
            "transforms": [{ "name": "top", "toolId": "art_transform_top_n", "inputName": "feed", "params": { "n": 3 } }],
            "widgets": [{ "slot": "main", "toolId": "art_widget_list", "bind": { "items": "top.items" } }],
            "exports": [{ "exportId": "csv", "toolId": "art_export_csv", "bind": { "rows": "top" } }],
        }),
        json!({
            "sources": [
                { "name": "9bad", "toolId": "art_widget_list" },
                { "name": "a", "toolId": "art_collect_rss", "params": { "url": 5, "extra": 1 }, "refreshSeconds": 5 },
                { "name": "a", "toolId": "art_collect_http_json", "params": { "url": "u", "method": "PATCH", "headers": [] } },
                { "name": 7, "toolId": 7 },
                { "name": "b", "toolId": "art_collect_http_text", "refreshSeconds": null, "params": ["x"] },
                { "toolId": "" },
                "text",
            ],
            "transforms": [
                { "name": "t2", "toolId": "art_transform_sort", "inputName": "t1", "position": 2 },
                { "name": "t1", "toolId": "art_transform_filter", "inputName": "b", "position": "1", "params": { "where": "x" } },
                { "name": "a", "toolId": "nope", "inputName": "zz" },
                { "name": "t3", "toolId": "art_widget_list" },
                { "name": "", "toolId": "art_transform_diff" },
                { "name": "t4", "toolId": "art_transform_top_n" },
            ],
            "widgets": [
                { "slot": "s", "toolId": "art_widget_list", "bind": { "items": "ghost.x", "x": 1 } },
                { "slot": "s" },
                { "slot": "bad slot", "toolId": "art_widget_table", "params": { "rows": [] } },
                { "slot": "k", "toolId": "art_widget_kpi_card" },
            ],
            "exports": [
                { "exportId": "", "toolId": "art_widget_list" },
                { "exportId": "e", "toolId": "art_export_json", "bind": { "data": "t1.rows" } },
                { "exportId": "e", "toolId": "art_export_markdown" },
            ],
        }),
        json!({ "sources": [null] }),
        json!({ "sources": [{ "name": "a", "toolId": "art_collect_rss", "params": { "url": "u" } }], "transforms": [null] }),
    ];
    let op = json!({
        "fn": "registry",
        "searches": searches,
        "ids": ids,
        "specs": specs,
    });
    let rust = json!({
        "list": list(),
        "search": searches.iter().map(|(q, k)| search(q, *k)).collect::<Vec<_>>(),
        "describe": ids.iter().map(|id| describe(id)).collect::<Vec<_>>(),
        "validate": specs
            .iter()
            .map(|s| validate_pipeline(s).unwrap_or_else(|e| json!({ "error": e })))
            .collect::<Vec<_>>(),
    });
    let (pg, _db) = seeded().await;
    let node = node(&pg, &[op]);
    let node = &node["out"][0];
    for key in ["list", "search", "describe", "validate"] {
        let (r, n) = (rust[key].as_array().unwrap(), node[key].as_array().unwrap());
        assert_eq!(r.len(), n.len(), "{key}");
        for (i, (r, n)) in r.iter().zip(n).enumerate() {
            assert_eq!(r, n, "{key}[{i}] differs");
        }
    }
}

/// The fixture exercises what it claims.
#[test]
fn fixture_is_not_degenerate() {
    let want = recorded();
    let out = want["out"].as_array().unwrap();
    let has = |pred: &dyn Fn(&Value) -> bool| out.iter().any(pred);
    assert!(has(&|o| o["body"]["error"].is_null()
        && o["body"].as_str().is_some_and(|b| b.contains("aw-grid"))));
    assert!(has(&|o| o["body"]
        .as_str()
        .is_some_and(|b| b.contains("aw-slot-error"))));
    assert!(
        has(&|o| o["status"].as_f64() == Some(200.0))
            && has(&|o| o["status"].as_f64() == Some(404.0))
            && has(&|o| o["text"] == "Export failed")
    );
    assert!(has(&|o| o["errors"]
        .as_object()
        .is_some_and(|e| e.len() >= 4)));
    assert!(has(&|o| o["error"]
        .as_str()
        .is_some_and(|e| e.starts_with("URL blocked (SSRF guard)"))));
    assert!(has(&|o| o["ok"] == true) && has(&|o| o["error"] == "bundler: import not allowed: y"));
}

/// A malformed bind is a render failure for widgets, but an export failure
/// outcome for downloads. Neither operation may mutate the saved definition.
#[tokio::test]
async fn malformed_bind_paths_fail_without_rewriting_saved_definitions() {
    let (_pg, db) = seeded().await;
    sqlx::query("UPDATE artifact_widgets SET bind_json = '{\"rows\":42}'::jsonb WHERE artifact_id = $1::uuid AND slot = 'top_table'")
        .bind(E1).execute(&db).await.unwrap();
    let error = render_embed(&db, E1, "dashboard", "Board", None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("expr.split is not a function"),
        "{error}"
    );
    sqlx::query("UPDATE artifact_exports SET bind_json = '{\"rows\":42}'::jsonb WHERE artifact_id = $1::uuid AND export_id = 'csv'")
        .bind(E1).execute(&db).await.unwrap();
    assert_eq!(
        run_export(&db, E1, "csv").await.unwrap(),
        ExportRun::Failed("expr.split is not a function".into())
    );
    let saved: String = sqlx::query_scalar(
        "SELECT bind_json::text FROM artifact_exports WHERE artifact_id = $1::uuid AND export_id = 'csv'",
    )
    .bind(E1)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&saved).unwrap(),
        json!({"rows": 42})
    );
    // Missing public ids remain 404 even when another export is malformed.
    assert_eq!(
        run_export(&db, E1, "absent").await.unwrap(),
        ExportRun::NotFound
    );
    db.close().await;
}

/// A missing bind removes a literal fallback; explicit null remains a value.
#[tokio::test]
async fn export_binds_distinguish_missing_and_null_without_cross_artifact_reads() {
    let (_pg, db) = seeded().await;
    sqlx::query("UPDATE artifact_exports SET tool_id = 'art_export_json', params_json = '{\"data\":\"fallback\"}'::jsonb, bind_json = '{\"data\":\"absent.value\"}'::jsonb WHERE artifact_id = $1::uuid AND export_id = 'csv'")
        .bind(E1).execute(&db).await.unwrap();
    assert!(matches!(
        run_export(&db, E1, "csv").await.unwrap(),
        ExportRun::Failed(_)
    ));
    sqlx::query("UPDATE artifact_exports SET bind_json = '{\"data\":\"empty\"}'::jsonb WHERE artifact_id = $1::uuid AND export_id = 'csv'")
        .bind(E1).execute(&db).await.unwrap();
    let ExportRun::Done(export) = run_export(&db, E1, "csv").await.unwrap() else {
        panic!("a source without snapshots binds explicit null");
    };
    assert_eq!(export.body, "null");
    assert_eq!(
        run_export(&db, E2, "csv").await.unwrap(),
        ExportRun::NotFound
    );
    db.close().await;
}
