//! Artifacts tool parity: the same calls run through Node's handlers
//! (tests/artifacts-tool-peer.ts, src/tools/artifacts/index.ts) and through
//! [`octipus_tools::Artifacts`], each against its own copy of one migrated
//! and seeded database and its own bundles directory. Schemas, descriptions,
//! permissions, answers and the resulting artifact rows (artifacts,
//! versions, sources, transforms, widgets, exports, agent refresh) and
//! carried bundles must be equal, with fresh times masked and new ids
//! numbered by first appearance across answers and rows together.
//! `fixtures/artifacts_tool.json` is Node's result, recorded with
//! `RECORD_ARTIFACTS_TOOL_FIXTURE=1`, so the check outlives src/.
//!
//! The Rust side runs with a test [`ArtifactsHost`]: the toolbox families
//! of the ids the ops use, the space roles Node's `can` table gives, a bundle
//! build that succeeds (Node's esbuild builds the same scripts), and no
//! plugin servers. Its event calls are checked in `host_sees_the_side_effects`.
//!
//! The deliberate fixes (known issue #10: no SQL in errors, a non-uuid
//! source id is `source not found`) are checked by `rust_fixes_node_defects`;
//! the live test also asserts that Node still shows the defect.
//!
//! Needs Docker (label `octipus-rust-test=1`, removed on drop); the live
//! comparison also needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use octipus_artifacts::repository::Artifact;
use octipus_tools::environment::SpaceRun;
use octipus_tools::permissions::Level;
use octipus_tools::{ArtifactUrls, Artifacts, ArtifactsHost, ToolContext, ToolGroup, call};
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const W2: &str = "aaaaaaaa-0000-4000-8000-000000000002";
const WS: &str = "aaaaaaaa-0000-4000-8000-000000000003";
const A1: &str = "a1000000-0000-4000-8000-000000000001";
const A2: &str = "a2000000-0000-4000-8000-000000000002";
const A5: &str = "a5000000-0000-4000-8000-000000000005";
const A6: &str = "a6000000-0000-4000-8000-000000000006";
const A7: &str = "a7000000-0000-4000-8000-000000000007";
const A8: &str = "a8000000-0000-4000-8000-000000000008";
const V1: &str = "f1000000-0000-4000-8000-000000000001";
const V8: &str = "f8000000-0000-4000-8000-000000000008";
const S1: &str = "c1000000-0000-4000-8000-000000000001";
const S2: &str = "c2000000-0000-4000-8000-000000000002";
const ABSENT: &str = "a9000000-0000-4000-8000-000000000009";
/// Ids the seed fixes; every other uuid is generated.
const SEEDED: [&str; 16] = [
    U1,
    U2,
    W1,
    W2,
    WS,
    A1,
    A2,
    "a3000000-0000-4000-8000-000000000003",
    "a4000000-0000-4000-8000-000000000004",
    A5,
    A6,
    A7,
    A8,
    V1,
    V8,
    S1,
];
const PUBLIC_URL: &str = "https://octi.test";

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}');
INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
  ('aaaaaaaa-0000-4000-8000-000000000001', '11111111-1111-4111-8111-111111111111', 'personal', 'P1', 'p1', 'p1'),
  ('aaaaaaaa-0000-4000-8000-000000000002', '22222222-2222-4222-8222-222222222222', 'personal', 'P2', 'p2', 'p2'),
  ('aaaaaaaa-0000-4000-8000-000000000003', NULL, 'shared', 'Space', 'space', 'space');
INSERT INTO artifacts (id, slug, workspace_id, created_by_user_id, title, type, visibility, created_at, updated_at, deleted_at) VALUES
  ('a1000000-0000-4000-8000-000000000001', 'report', 'aaaaaaaa-0000-4000-8000-000000000001', '11111111-1111-4111-8111-111111111111', 'Report', 'html', 'workspace', '2020-01-01Z', '2020-01-01Z', NULL),
  ('a2000000-0000-4000-8000-000000000002', 'secret', 'aaaaaaaa-0000-4000-8000-000000000001', '22222222-2222-4222-8222-222222222222', 'Secret', 'html', 'private', '2020-01-02Z', '2020-01-02Z', NULL),
  ('a3000000-0000-4000-8000-000000000003', 'taken', 'aaaaaaaa-0000-4000-8000-000000000002', '22222222-2222-4222-8222-222222222222', 'Elsewhere', 'html', 'public', '2020-01-03Z', '2020-01-03Z', NULL),
  ('a4000000-0000-4000-8000-000000000004', 'gone', 'aaaaaaaa-0000-4000-8000-000000000001', '11111111-1111-4111-8111-111111111111', 'Gone', 'html', 'workspace', '2020-01-04Z', '2020-01-04Z', '2020-02-01Z'),
  ('a5000000-0000-4000-8000-000000000005', 'space-page', 'aaaaaaaa-0000-4000-8000-000000000003', '22222222-2222-4222-8222-222222222222', 'Space page', 'dashboard', 'workspace', '2020-01-05Z', '2020-01-05Z', NULL),
  ('a6000000-0000-4000-8000-000000000006', 'taken', 'aaaaaaaa-0000-4000-8000-000000000001', '11111111-1111-4111-8111-111111111111', 'Mine', 'table', 'workspace', '2020-01-06Z', '2020-01-06Z', NULL),
  ('a7000000-0000-4000-8000-000000000007', 'empty', 'aaaaaaaa-0000-4000-8000-000000000001', '11111111-1111-4111-8111-111111111111', 'Empty', 'news', 'signed', '2020-01-07Z', '2020-01-07Z', NULL),
  ('a8000000-0000-4000-8000-000000000008', 'purge-me', 'aaaaaaaa-0000-4000-8000-000000000001', '11111111-1111-4111-8111-111111111111', 'Purge me', 'html', 'public', '2020-01-08Z', '2020-01-08Z', NULL);
INSERT INTO artifact_versions (id, artifact_id, html_template, css, change_summary, created_by_user_id, created_at) VALUES
  ('f1000000-0000-4000-8000-000000000001', 'a1000000-0000-4000-8000-000000000001', '<button data-octi-h="h0">Go</button> {{data.feed.title}}', 'b{color:red}', 'first', '11111111-1111-4111-8111-111111111111', '2020-01-01Z'),
  ('f8000000-0000-4000-8000-000000000008', 'a8000000-0000-4000-8000-000000000008', '<p>x</p>', '', 'first', '11111111-1111-4111-8111-111111111111', '2020-01-08Z');
UPDATE artifacts SET current_version_id = 'f1000000-0000-4000-8000-000000000001' WHERE id = 'a1000000-0000-4000-8000-000000000001';
UPDATE artifacts SET current_version_id = 'f8000000-0000-4000-8000-000000000008' WHERE id = 'a8000000-0000-4000-8000-000000000008';
INSERT INTO artifact_data_sources (id, artifact_id, name, kind, config_json, refresh_seconds, principal_id, created_at, updated_at) VALUES
  ('c1000000-0000-4000-8000-000000000001', 'a1000000-0000-4000-8000-000000000001', 'feed', 'rss', '{"url": "https://example.invalid/feed"}', 600, '11111111-1111-4111-8111-111111111111', '2020-01-01Z', '2020-01-01Z'),
  ('c2000000-0000-4000-8000-000000000002', 'a6000000-0000-4000-8000-000000000006', 'other', 'http', '{}', 300, '11111111-1111-4111-8111-111111111111', '2020-01-06Z', '2020-01-06Z');
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/artifacts_tool.json")
}

/// U1 in their personal workspace.
fn personal() -> Value {
    json!({ "userId": U1, "workspaceId": W1 })
}

/// U1 as a member of the space with `role`.
fn space(role: &str) -> Value {
    let scope = if role == "guest" {
        json!({ "rooms": [], "folders": [] })
    } else {
        Value::Null
    };
    json!({ "userId": U1, "workspaceId": WS, "space": { "workspaceId": WS, "role": role, "scope": scope } })
}

fn op(ctx: Value, tool: &str, args: Value) -> Value {
    json!({ "ctx": ctx, "tool": tool, "args": args })
}

fn p(tool: &str, args: Value) -> Value {
    op(personal(), tool, args)
}

fn ops() -> Vec<Value> {
    vec![
        p("list_live_artifacts", json!({})),
        p(
            "create_live_artifact",
            json!({ "slug": "Bad Slug", "title": "x", "type": "html" }),
        ),
        op(
            json!({ "userId": U1, "workspaceId": null }),
            "create_live_artifact",
            json!({ "slug": "ok", "title": "x", "type": "html" }),
        ),
        p(
            "create_live_artifact",
            json!({ "slug": "long", "title": "x", "type": "html", "refresh_instruction": "x".repeat(4001) }),
        ),
        p(
            "create_live_artifact",
            json!({ "slug": "taken", "title": "Pub", "type": "html", "visibility": "public" }),
        ),
        p(
            "create_live_artifact",
            json!({
                "slug": "dash", "title": "Dash", "type": "dashboard", "visibility": "public",
                "html_template": "<p>{{data.feed.title}} {{ data.missing.x }}</p><script>console.log(1)</script>",
                "css": "p{color:blue}",
                "sources": [
                    { "name": "feed", "kind": "toolbox", "tool_id": " art_collect_rss ", "config": { "url": "https://example.invalid/rss" } },
                    { "name": "extra", "kind": "http", "config": { "url": "https://example.invalid" }, "refresh_seconds": 60 },
                ],
                "refresh_instruction": "  Summarise the feed.  ",
            }),
        ),
        p(
            "create_live_artifact",
            json!({ "slug": "half", "title": "Half", "type": "html", "sources": [{ "name": "a", "kind": "toolbox", "tool_id": "art_collect_nope" }] }),
        ),
        p(
            "create_live_artifact",
            json!({ "slug": "half-2", "title": "Half 2", "type": "html", "sources": [{ "name": "w", "kind": "toolbox", "tool_id": "art_widget_table" }] }),
        ),
        p(
            "create_live_artifact",
            json!({ "slug": "half-3", "title": "Half 3", "type": "html", "sources": [{ "name": "h", "kind": "http", "tool_id": "art_collect_rss" }] }),
        ),
        p(
            "create_live_artifact",
            json!({ "slug": "half-4", "title": "Half 4", "type": "html", "sources": [{ "name": "t", "kind": "toolbox" }] }),
        ),
        p(
            "create_live_artifact",
            json!({ "slug": "plain", "title": "Plain", "type": "table", "visibility": "private", "css": "" }),
        ),
        p(
            "create_live_artifact",
            json!({ "slug": "styled", "title": "Styled", "type": "rss", "visibility": "signed", "css": "a{}" }),
        ),
        p("create_live_artifact", json!({ "slug": "x" })),
        p(
            "update_live_artifact",
            json!({ "id": A1, "css": "p{margin:0}" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": A1, "title": "Report v2", "html_template": "<p>{{data.feed.x}} {{data.nope}}</p>", "change_summary": "rewrite" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": A1, "html_template": "<i data-octi-h=\"h1\">x</i>" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": A1, "visibility": "public" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": A6, "visibility": "public" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": A6, "title": "", "visibility": "signed" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": A2, "title": "mine now" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": ABSENT, "title": "x" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": "not-a-uuid", "title": "x" }),
        ),
        p("update_live_artifact", json!({ "id": A6 })),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "t", "kind": "toolbox" }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "t", "kind": "toolbox", "tool_id": "art_collect_nope" }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "t", "kind": "toolbox", "tool_id": "art_widget_table" }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "t", "kind": "http", "tool_id": "art_collect_rss" }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "t", "kind": "http", "refresh_seconds": 10 }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "t", "kind": "http", "refresh_seconds": "60" }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "feed2", "kind": "rss", "config": { "url": "https://example.invalid/2" }, "refresh_seconds": 45 }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "box", "kind": "toolbox", "tool_id": "art_collect_rss", "config": { "server": "not-a-plugin" } }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": ABSENT, "name": "t", "kind": "http" }),
        ),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "t" }),
        ),
        p(
            "remove_artifact_data_source",
            json!({ "artifact_id": A1, "source_id": S2 }),
        ),
        p(
            "remove_artifact_data_source",
            json!({ "artifact_id": A1, "source_id": S1 }),
        ),
        p(
            "remove_artifact_data_source",
            json!({ "artifact_id": A1, "source_id": S1 }),
        ),
        p(
            "add_artifact_transform",
            json!({ "artifact_id": A1, "name": "top", "tool_id": "art_transform_top_n", "input_name": "feed2", "params": { "n": 3 }, "position": 2 }),
        ),
        p(
            "add_artifact_transform",
            json!({ "artifact_id": A1, "name": "first", "tool_id": "art_transform_sort", "input_name": "feed2" }),
        ),
        p(
            "add_artifact_widget",
            json!({ "artifact_id": A1, "slot": "tbl", "tool_id": "art_widget_table", "bind": { "rows": "top.items" }, "params": { "span": 2 } }),
        ),
        p(
            "add_artifact_widget",
            json!({ "artifact_id": A1, "slot": "kpi", "tool_id": "art_widget_kpi_card", "position": -1 }),
        ),
        p(
            "add_artifact_export",
            json!({ "artifact_id": A1, "export_id": "a b", "tool_id": "art_export_csv" }),
        ),
        p(
            "add_artifact_export",
            json!({ "artifact_id": A1, "export_id": "csv_1", "tool_id": "art_export_csv", "bind": { "rows": "top.items" } }),
        ),
        p(
            "add_artifact_export",
            json!({ "artifact_id": A1, "export_id": "md", "tool_id": "art_export_markdown", "params": { "title": "T" } }),
        ),
        p("get_live_artifact", json!({ "slug": " report " })),
        p(
            "remove_artifact_transform",
            json!({ "artifact_id": A1, "name": "first" }),
        ),
        p(
            "remove_artifact_transform",
            json!({ "artifact_id": A1, "name": "never" }),
        ),
        p(
            "remove_artifact_widget",
            json!({ "artifact_id": A1, "slot": "kpi" }),
        ),
        p(
            "remove_artifact_export",
            json!({ "artifact_id": A1, "export_id": "md" }),
        ),
        p("get_live_artifact", json!({ "id": A1 })),
        p("get_live_artifact", json!({ "id": A7 })),
        p("get_live_artifact", json!({ "slug": "secret" })),
        p("get_live_artifact", json!({ "slug": "gone" })),
        p("get_live_artifact", json!({ "slug": "  " })),
        p("get_live_artifact", json!({})),
        p("refresh_live_artifact", json!({ "id": A7 })),
        p("refresh_live_artifact", json!({ "id": ABSENT })),
        p("delete_live_artifact", json!({ "id": A7 })),
        p("delete_live_artifact", json!({ "id": A7 })),
        p(
            "delete_live_artifact",
            json!({ "id": A8, "purge_now": true }),
        ),
        p(
            "delete_live_artifact",
            json!({ "id": A2, "purge_now": true }),
        ),
        p("list_live_artifacts", json!({})),
        op(
            space("viewer"),
            "update_live_artifact",
            json!({ "id": A5, "title": "x" }),
        ),
        op(
            space("viewer"),
            "create_live_artifact",
            json!({ "slug": "nope", "title": "x", "type": "html" }),
        ),
        op(
            space("viewer"),
            "get_live_artifact",
            json!({ "slug": "space-page" }),
        ),
        op(space("editor"), "list_live_artifacts", json!({})),
        op(
            space("editor"),
            "add_artifact_data_source",
            json!({ "artifact_id": A5, "name": "m", "kind": "mcp" }),
        ),
        op(
            space("editor"),
            "create_live_artifact",
            json!({ "slug": "agent", "title": "x", "type": "html", "refresh_instruction": "do it" }),
        ),
        op(
            space("editor"),
            "create_live_artifact",
            json!({ "slug": "tooled", "title": "x", "type": "html", "sources": [{ "name": "t", "kind": "tool" }] }),
        ),
        op(
            space("editor"),
            "create_live_artifact",
            json!({ "slug": "space-new", "title": "Space new", "type": "html", "visibility": "public" }),
        ),
        op(space("guest"), "list_live_artifacts", json!({})),
        op(space("guest"), "get_live_artifact", json!({ "id": A5 })),
        op(
            json!({ "userId": U1, "workspaceId": WS }),
            "list_live_artifacts",
            json!({}),
        ),
        op(
            json!({ "userId": U1, "workspaceId": "nope" }),
            "list_live_artifacts",
            json!({}),
        ),
        op(
            json!({ "userId": U2, "workspaceId": W1 }),
            "list_live_artifacts",
            json!({}),
        ),
        p("nope", json!({})),
    ]
}

/// Calls where Rust deliberately differs from Node: `(op, Rust's answer)`.
fn fixed() -> Vec<(Value, Value)> {
    let failed = json!({ "error": "Artifact query failed." });
    vec![
        // Node's `uniqueViolation` reads `constraint`; postgres-js names it
        // `constraint_name`, so Node throws the insert instead of the conflict.
        (
            p(
                "create_live_artifact",
                json!({ "slug": "report", "title": "Dup", "type": "html" }),
            ),
            json!({ "result": {
                "error": "slug \"report\" is already used in this workspace. Retry with slug \"report-2\" (free), or update the existing artifact (list_live_artifacts finds it).",
                "code": "slug_taken", "slug": "report", "suggested_slug": "report-2",
            } }),
        ),
        (
            p(
                "create_live_artifact",
                json!({ "slug": "bogus", "title": "x", "type": "bogus" }),
            ),
            failed.clone(),
        ),
        (
            p(
                "add_artifact_data_source",
                json!({ "artifact_id": A1, "name": "feed", "kind": "bogus" }),
            ),
            failed.clone(),
        ),
        (
            p(
                "add_artifact_transform",
                json!({ "artifact_id": A1, "name": "t", "tool_id": "x", "input_name": "i", "position": 1.5 }),
            ),
            failed.clone(),
        ),
        (
            p(
                "remove_artifact_data_source",
                json!({ "artifact_id": A1, "source_id": "c1000000" }),
            ),
            json!({ "result": { "error": "source not found" } }),
        ),
    ]
}

/// Fresh times masked, seeded ones (2020) kept. Each new id becomes
/// `<new N>` by first appearance within `v`: mask answers and rows as ONE
/// document, so identity survives.
fn mask(v: &Value) -> Value {
    let time = regex::Regex::new(r"20[2-9]\d-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z").unwrap();
    let id =
        regex::Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap();
    let text = v.to_string();
    let text = time.replace_all(&text, |c: &regex::Captures| {
        if c[0].starts_with("2020-") {
            c[0].to_owned()
        } else {
            "<time>".to_owned()
        }
    });
    let mut seen: Vec<String> = Vec::new();
    let text = id.replace_all(&text, |c: &regex::Captures| {
        let id = &c[0];
        if SEEDED.contains(&id) || id == S2 || id == ABSENT {
            return id.to_owned();
        }
        let n = seen.iter().position(|s| s == id).unwrap_or_else(|| {
            seen.push(id.to_owned());
            seen.len() - 1
        });
        format!("<new {}>", n + 1)
    });
    serde_json::from_str(&text).unwrap()
}

/// Copy of the bundles a test sees: only the seeded bundles (`SEED`) and
/// where they were carried; built bundles are the host's (esbuild in Node).
fn bundles(root: &Path) -> Value {
    let mut out = Vec::new();
    for a in std::fs::read_dir(root).unwrap().flatten() {
        for v in std::fs::read_dir(a.path()).unwrap().flatten() {
            let file = v.path().join("bundle.js");
            if std::fs::read_to_string(&file).is_ok_and(|s| s == "SEED") {
                out.push(format!(
                    "{}/{}",
                    a.file_name().to_string_lossy(),
                    v.file_name().to_string_lossy()
                ));
            }
        }
    }
    out.sort();
    json!(out)
}

fn seed_bundles() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (a, v) in [(A1, V1), (A8, V8)] {
        let d = dir.path().join(a).join(v);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("bundle.js"), "SEED").unwrap();
    }
    dir
}

async fn rows(db: &PgPool) -> Value {
    let q = |sql: &'static str| async move {
        let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(json_agg(t), '[]')::text FROM ({sql}) t"
        )))
        .fetch_one(db)
        .await
        .unwrap();
        serde_json::from_str::<Value>(&text).unwrap()
    };
    json!({
        "artifacts": q("SELECT slug, workspace_id::text AS ws, created_by_user_id::text AS by, created_by_agent_id AS agent, \
            title, type::text, visibility::text, deleted_at IS NOT NULL AS deleted, \
            (SELECT change_summary FROM artifact_versions v WHERE v.id = a.current_version_id) AS current \
            FROM artifacts a ORDER BY workspace_id, slug, id").await,
        "versions": q("SELECT a.slug, v.html_template, v.css, v.change_summary, v.schema_json, v.created_by_user_id::text AS by \
            FROM artifact_versions v JOIN artifacts a ON a.id = v.artifact_id ORDER BY a.slug, v.created_at, v.change_summary").await,
        "sources": q("SELECT a.slug, s.id::text AS id, s.name, s.kind::text, s.tool_id, s.config_json, s.refresh_seconds, s.principal_id, s.last_status::text \
            FROM artifact_data_sources s JOIN artifacts a ON a.id = s.artifact_id ORDER BY a.slug, s.name").await,
        "transforms": q("SELECT a.slug, t.name, t.tool_id, t.input_name, t.params_json, t.position \
            FROM artifact_transforms t JOIN artifacts a ON a.id = t.artifact_id ORDER BY a.slug, t.name").await,
        "widgets": q("SELECT a.slug, w.slot, w.tool_id, w.bind_json, w.params_json, w.position \
            FROM artifact_widgets w JOIN artifacts a ON a.id = w.artifact_id ORDER BY a.slug, w.slot").await,
        "exports": q("SELECT a.slug, e.export_id, e.tool_id, e.bind_json, e.params_json \
            FROM artifact_exports e JOIN artifacts a ON a.id = e.artifact_id ORDER BY a.slug, e.export_id").await,
        "refresh": q("SELECT a.slug, r.owner_user_id::text AS owner, r.instruction, r.instruction_set_by \
            FROM artifact_agent_refresh r JOIN artifacts a ON a.id = r.artifact_id ORDER BY a.slug").await,
    })
}

fn node(url: &str, root: &Path, ops: &[Value]) -> Value {
    let repo = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(repo.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(repo.join("scripts/md-loader.mjs"))
        .arg(repo.join("rust/crates/octipus-tools/tests/artifacts-tool-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .current_dir(&repo)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TMPDIR", std::env::temp_dir())
        .env("TSX_TSCONFIG_PATH", repo.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("TZ", "UTC")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("PUBLIC_URL", format!("{PUBLIC_URL}/"))
        .env("ARTIFACT_BUNDLES_DIR", root)
        .env("DATABASE_URL", url)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "artifacts tool peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

/// The test host: Node's `can` table for the space role, the toolbox
/// families of the ids the ops use, a successful build, no plugin servers.
#[derive(Clone, Default)]
struct Host {
    role: Arc<Mutex<String>>,
    events: Arc<Mutex<Vec<String>>>,
    /// A source whose refresh fails at once.
    fail_source: Option<&'static str>,
}

impl Host {
    fn log(&self, event: String) {
        self.events.lock().unwrap().push(event);
    }
}

impl ArtifactsHost for Host {
    fn space_write(&self, _ctx: &ToolContext) -> Result<(), String> {
        let role = self.role.lock().unwrap().clone();
        if matches!(role.as_str(), "owner" | "editor") {
            Ok(())
        } else {
            Err(format!("Your role ({role}) cannot write in this space"))
        }
    }

    async fn toolbox_family(&self, tool_id: &str) -> Option<String> {
        match tool_id {
            "art_collect_rss" => Some("collect".into()),
            "art_widget_table" => Some("widget".into()),
            _ => None,
        }
    }

    async fn plugin_protection_refusal(&self, _session_id: &str, server: &str) -> Option<String> {
        (server == "plugin-locked").then(|| "locked".into())
    }

    async fn refresh_source(&self, source_id: &str) -> Result<Value, String> {
        self.log(format!("refresh {source_id}"));
        if self.fail_source == Some(source_id) {
            return Err(format!("refresh of {source_id} failed"));
        }
        // Suspend so a cancelling join drops this run before it ends.
        tokio::task::yield_now().await;
        self.log(format!("refreshed {source_id}"));
        Ok(json!({ "sourceId": source_id, "ok": true }))
    }

    fn schedule_refresh(&self, source_id: &str) {
        self.log(format!("schedule {source_id}"));
    }

    async fn build_bundle(
        &self,
        artifact_id: &str,
        _version_id: &str,
        source: &str,
    ) -> Result<(), String> {
        self.log(format!("build {artifact_id}"));
        if source.contains("SYNTAX") {
            Err("Unexpected token".into())
        } else {
            Ok(())
        }
    }

    fn announce_version(&self, artifact_id: &str, _version_id: &str) {
        self.log(format!("announce {artifact_id}"));
    }

    fn artifact_created(&self, artifact: &Artifact, user_id: &str, agent_id: &str) {
        self.log(format!("created {} {user_id} {agent_id}", artifact.slug));
    }

    fn revoke_viewers(&self, artifact_id: &str, reason: &str) {
        self.log(format!("revoke {artifact_id} {reason}"));
    }
}

fn context(ctx: &Value) -> ToolContext {
    let space = ctx.get("space").filter(|s| !s.is_null());
    let role = space.map_or("", |s| s["role"].as_str().unwrap());
    ToolContext {
        agent_id: "agent-1".into(),
        user_id: ctx["userId"].as_str().unwrap().into(),
        role: "general".into(),
        workspace_id: ctx["workspaceId"].as_str().map(Into::into),
        in_space: space.is_some(),
        own_turns_only: role == "guest",
        space: space.map(|s| SpaceRun {
            workspace_id: s["workspaceId"].as_str().unwrap().into(),
            github_token: None,
            may_write: matches!(role, "owner" | "editor"),
            author: None,
            guest_folders: (role == "guest").then(Vec::new),
        }),
        ..ToolContext::default()
    }
}

async fn rust_with(db: &PgPool, root: &Path, host: Host, ops: &[Value]) -> Vec<Value> {
    let urls = ArtifactUrls {
        public_base: PUBLIC_URL.into(),
        subdomain: None,
    };
    let group: Arc<dyn ToolGroup> = Arc::new(Artifacts::new(
        db.clone(),
        root.to_path_buf(),
        urls,
        host.clone(),
    ));
    let mut answers = Vec::new();
    for op in ops {
        let ctx = context(&op["ctx"]);
        *host.role.lock().unwrap() = op["ctx"]["space"]["role"].as_str().unwrap_or("").into();
        let (g, name, args) = (
            Arc::clone(&group),
            op["tool"].as_str().unwrap().to_owned(),
            op["args"].as_object().cloned().unwrap(),
        );
        let answer = tokio::task::spawn_blocking(move || call(g.as_ref(), &name, &args, &ctx))
            .await
            .unwrap();
        answers.push(match answer {
            Ok(result) => json!({ "result": result }),
            Err(e) => json!({ "error": e.message() }),
        });
    }
    answers
}

async fn rust(db: &PgPool, root: &Path, ops: &[Value]) -> Vec<Value> {
    rust_with(db, root, Host::default(), ops).await
}

/// Rust's schemas in the peer's shape.
fn rust_schemas() -> Value {
    let group = Artifacts::new(
        PgPool::connect_lazy("postgres://localhost/unused").unwrap(),
        PathBuf::new(),
        ArtifactUrls::default(),
        Host::default(),
    );
    let schemas: Vec<Value> = group
        .handlers()
        .iter()
        .map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "permissionAction": h.permission_action }))
        .collect();
    let permissions: Vec<Value> = group
        .permissions()
        .iter()
        .map(|p| {
            let level = match p.default_level {
                Level::Allow => "ALLOW",
                Level::Ask => "ASK",
                Level::Deny => "DENY",
            };
            json!({ "action": p.action, "description": p.description, "defaultLevel": level })
        })
        .collect();
    json!({ "schemas": schemas, "permissions": permissions })
}

/// One seeded database per side, copied from the migrated one.
async fn databases(url: &str, pool: PgPool) -> (String, String) {
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    for name in ["node_side", "rust_side"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE octipus"
        )))
        .execute(&admin)
        .await
        .unwrap();
        let db = PgPool::connect(&url.replace("/octipus", &format!("/{name}")))
            .await
            .unwrap();
        sqlx::raw_sql(SEED).execute(&db).await.unwrap();
        db.close().await;
    }
    admin.close().await;
    (
        url.replace("/octipus", "/node_side"),
        url.replace("/octipus", "/rust_side"),
    )
}

/// `bundles` is a set of carried paths, not an ordered list. `bundles()`
/// sorts the raw paths, but a carried version's random UUID sorts before or
/// after a seeded one by chance, so the set is sorted again after masking.
fn snapshot(answers: Vec<Value>, rows: Value, bundles: Value) -> Value {
    let mut snap = mask(&json!({ "answers": answers, "rows": rows, "bundles": bundles }));
    if let Some(paths) = snap["bundles"].as_array_mut() {
        paths.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    snap
}

#[test]
fn snapshot_bundles_order_ignores_the_raw_uuid_order() {
    let seeded = format!("{A1}/{V1}");
    let (low, high) = (
        format!("{A1}/00000000-0000-4000-8000-0000000000aa"),
        format!("{A1}/ffffffff-0000-4000-8000-0000000000aa"),
    );
    let before = snapshot(vec![], json!({}), json!([low, seeded]));
    let after = snapshot(vec![], json!({}), json!([seeded, high]));
    assert_eq!(before["bundles"], after["bundles"]);
    assert_eq!(before["bundles"], json!([format!("{A1}/<new 1>"), seeded]));
    // Membership still counts: a missing carried bundle is a difference.
    assert_ne!(
        before["bundles"],
        snapshot(vec![], json!({}), json!([seeded]))["bundles"]
    );
}

#[test]
fn snapshot_bundle_membership_and_other_array_order_still_count() {
    let first = format!("{A1}/{V1}");
    let second = format!("{A8}/{V8}");
    let answers = vec![json!("first"), json!("second")];
    let rows = json!({"ordered": ["first", "second"]});
    let expected = snapshot(answers.clone(), rows.clone(), json!([first, second]));
    assert_eq!(
        expected,
        snapshot(answers.clone(), rows.clone(), json!([second, first]))
    );
    // Sorting must preserve cardinality and stable path identity.
    for changed in [
        json!([]),
        json!([first]),
        json!([first, second, "extra/version"]),
        json!([first, second, second]),
        json!([first, "renamed/version"]),
    ] {
        assert_ne!(expected, snapshot(answers.clone(), rows.clone(), changed));
    }
    assert_ne!(
        expected,
        snapshot(
            vec![json!("second"), json!("first")],
            rows,
            json!([first, second])
        )
    );
    assert_ne!(
        expected,
        snapshot(
            answers,
            json!({"ordered": ["second", "first"]}),
            json!([first, second])
        )
    );
    assert_eq!(snapshot(vec![], json!({}), json!([]))["bundles"], json!([]));
}

#[test]
fn snapshot_detects_changed_or_missing_bundle_content() {
    let root = seed_bundles();
    let expected = snapshot(vec![], json!({}), bundles(root.path()));
    assert_eq!(expected["bundles"].as_array().unwrap().len(), 2);
    let file = root.path().join(A1).join(V1).join("bundle.js");
    // Each mutation is local to this temporary directory; even a trailing
    // newline must fail the exact SEED check used by the parity comparison.
    for content in ["", "CHANGED", "SEED\n"] {
        std::fs::write(&file, content).unwrap();
        assert_ne!(expected, snapshot(vec![], json!({}), bundles(root.path())));
    }
    std::fs::rename(&file, file.with_extension("missing")).unwrap();
    assert_ne!(expected, snapshot(vec![], json!({}), bundles(root.path())));
    std::fs::write(&file, "SEED").unwrap();
    assert_eq!(expected, snapshot(vec![], json!({}), bundles(root.path())));
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/artifacts_tool.json (record with RECORD_ARTIFACTS_TOOL_FIXTURE=1)"),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ops();

    let node_root = seed_bundles();
    let from_node = node(&node_url, node_root.path(), &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let node_answers: Vec<Value> = serde_json::from_value(from_node["answers"].clone()).unwrap();
    let got = snapshot(
        node_answers,
        rows(&node_db).await,
        bundles(node_root.path()),
    );

    let rust_root = seed_bundles();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let rust_got = snapshot(
        rust(&rust_db, rust_root.path(), &ops).await,
        rows(&rust_db).await,
        bundles(rust_root.path()),
    );

    let schemas = rust_schemas();
    assert_eq!(
        schemas["permissions"], from_node["permissions"],
        "permissions differ"
    );
    let (r, n) = (
        schemas["schemas"].as_array().unwrap(),
        from_node["schemas"].as_array().unwrap(),
    );
    assert_eq!(r.len(), n.len(), "handler count");
    for (r, n) in r.iter().zip(n) {
        assert_eq!(r, n, "schema of {} differs", n["name"]);
    }

    assert_eq!(got["answers"].as_array().unwrap().len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["answers"][i], got["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_eq!(rust_got["rows"], got["rows"], "the rows differ");
    assert_eq!(
        rust_got["bundles"], got["bundles"],
        "the carried bundles differ"
    );

    // Node still leaks the query (#10).
    let (defects, _): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    let defect_root = seed_bundles();
    let answers = node(&node_url, defect_root.path(), &defects)["answers"].clone();
    for answer in answers.as_array().unwrap() {
        assert!(
            answer["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("Failed query")),
            "{answer}"
        );
    }

    let recorded_doc = json!({ "node": got, "schemas": { "schemas": from_node["schemas"], "permissions": from_node["permissions"] } });
    if std::env::var_os("RECORD_ARTIFACTS_TOOL_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&recorded_doc).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_eq!(
        recorded(),
        recorded_doc,
        "Node no longer gives the recorded answers"
    );
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let root = seed_bundles();
    let got = snapshot(
        rust(&db, root.path(), &ops()).await,
        rows(&db).await,
        bundles(root.path()),
    );
    let want = recorded();
    for (i, (g, w)) in got["answers"]
        .as_array()
        .unwrap()
        .iter()
        .zip(want["node"]["answers"].as_array().unwrap())
        .enumerate()
    {
        assert_eq!(g, w, "op {i} differs from the fixture");
    }
    assert_eq!(got, want["node"]);
    assert_eq!(rust_schemas(), want["schemas"]);
}

/// Known issue #10: no SQL in an answer, and refused calls write nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_fixes_node_defects() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let root = seed_bundles();
    let before = rows(&db).await;
    let (ops, expected): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    let got = rust(&db, root.path(), &ops).await;
    // The `bogus` type fails after nothing was written; the others likewise.
    assert_eq!(got, expected);
    assert_eq!(rows(&db).await, before, "a refused call wrote");
}

/// The host gets the events Node raises: schedule per source, the build of
/// a page script (and its failure as a warning), a new version announced,
/// viewers revoked on a visibility change, deletion and purge, the created
/// event; a plugin refusal stops the source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_sees_the_side_effects() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let root = seed_bundles();
    let host = Host::default();
    let calls = vec![
        p(
            "create_live_artifact",
            json!({ "slug": "s", "title": "S", "type": "html", "html_template": "<script>SYNTAX</script>",
            "sources": [{ "name": "f", "kind": "rss", "config": { "url": "u" } }] }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": A1, "visibility": "public", "css": "x" }),
        ),
        p(
            "update_live_artifact",
            json!({ "id": A1, "visibility": "public" }),
        ),
        p("refresh_live_artifact", json!({ "id": A1 })),
        p(
            "add_artifact_data_source",
            json!({ "artifact_id": A1, "name": "p", "kind": "mcp", "config": { "server": "plugin-locked" } }),
        ),
        p("delete_live_artifact", json!({ "id": A6 })),
        p(
            "delete_live_artifact",
            json!({ "id": A8, "purge_now": true }),
        ),
    ];
    let answers = rust_with(&db, root.path(), host.clone(), &calls).await;
    let build_warning = answers[0]["result"]["warnings"][0].as_str().unwrap();
    assert!(build_warning.starts_with("The page's JavaScript did not build, so it will render without behaviour: Unexpected token."), "{build_warning}");
    assert_eq!(answers[3]["result"]["refreshed"], 1);
    assert_eq!(answers[3]["result"]["results"][0]["sourceId"], S1);
    assert_eq!(
        answers[4]["result"]["error"],
        "a data source on plugin-locked is not allowed: locked"
    );
    assert!(!root.path().join(A8).exists(), "purge removes the bundles");
    let events = host.events.lock().unwrap().clone();
    let has = |prefix: &str| events.iter().filter(|e| e.starts_with(prefix)).count();
    assert_eq!(has("build "), 1, "{events:?}");
    assert_eq!(has("schedule "), 1, "{events:?}");
    assert_eq!(has("created s 11111111"), 1, "{events:?}");
    assert_eq!(has(&format!("announce {A1}")), 1, "{events:?}");
    assert_eq!(
        has(&format!("revoke {A1} Artifact visibility changed")),
        1,
        "the second public is no change: {events:?}"
    );
    assert_eq!(has(&format!("refresh {S1}")), 1, "{events:?}");
    assert_eq!(
        has(&format!("revoke {A6} Artifact deleted")),
        1,
        "{events:?}"
    );
    assert_eq!(
        has(&format!("revoke {A8} Artifact deleted")),
        1,
        "{events:?}"
    );
}

/// `Promise.all` keeps the siblings of a failed refresh running: every
/// source starts and finishes, and the failure is the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_failure_does_not_cancel_siblings() {
    const S3: &str = "c3000000-0000-4000-8000-000000000003";
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    sqlx::query(
        "INSERT INTO artifact_data_sources (id, artifact_id, name, kind, config_json, refresh_seconds, principal_id) \
         VALUES ($1::uuid, $2::uuid, 'second', 'http', '{}', 300, '11111111-1111-4111-8111-111111111111')",
    )
    .bind(S3)
    .bind(A1)
    .execute(&db)
    .await
    .unwrap();
    let root = seed_bundles();
    for fail in [S1, S3] {
        let host = Host {
            fail_source: Some(fail),
            ..Host::default()
        };
        let answers = rust_with(
            &db,
            root.path(),
            host.clone(),
            &[p("refresh_live_artifact", json!({ "id": A1 }))],
        )
        .await;
        assert_eq!(answers[0]["error"], format!("refresh of {fail} failed"));
        let events = host.events.lock().unwrap().clone();
        let ok = if fail == S1 { S3 } else { S1 };
        for e in [
            format!("refresh {S1}"),
            format!("refresh {S3}"),
            format!("refreshed {ok}"),
        ] {
            assert!(events.contains(&e), "{e} missing: {events:?}");
        }
    }
}

/// A closed pool exercises real query failures: plain answer, no SQL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_failures_never_expose_queries() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    let root = tempfile::tempdir().unwrap();
    let calls = vec![
        p("list_live_artifacts", json!({})),
        p(
            "create_live_artifact",
            json!({ "slug": "s", "title": "x", "type": "html" }),
        ),
        p("update_live_artifact", json!({ "id": A1, "title": "x" })),
        p("get_live_artifact", json!({ "slug": "report" })),
    ];
    assert_eq!(
        rust(&db, root.path(), &calls).await,
        vec![json!({ "error": "Artifact query failed." }); calls.len()]
    );
}

/// The fixture exercises every outcome the test claims to cover.
#[test]
fn fixture_is_not_degenerate() {
    let text = recorded().to_string();
    for needle in [
        "invalid slug",
        "Live artifacts need a workspace",
        "refresh_instruction is longer than 4000 characters",
        "public_slug_taken",
        "Its slug cannot change",
        "unknown toolbox tool",
        "is a widget tool, not a collector",
        "tool_id is only valid",
        "refresh_seconds must be a number",
        "but no source(s) with those names were created",
        "are attached but unused by the template",
        "but no source with that name exists",
        "share the in-app appUrl",
        "source not found",
        "Data source removed",
        "Transform attached",
        "Widget attached",
        "export_id must match",
        "https://octi.test/__artifacts__/a/report/export/csv_1",
        "slug or id is required",
        "purged in 30 days",
        "\"purged\":true",
        "Your role (viewer) cannot write in this space",
        "runs as your personal agent",
        "Personal repositories cannot write into a shared workspace",
        "Not a workspace id: nope",
        "Missing required parameter",
        "Summarise the feed.",
        "<time>",
        "<new 1>",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

/// Boundary values and null/empty updates must preserve Node's answers,
/// persisted values and carried scripts, not merely return success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boundaries_match_node_without_rerecording() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let calls = vec![
        p(
            "create_live_artifact",
            json!({"slug": "x".repeat(65), "title": "Too long", "type": "html"}),
        ),
        p(
            "create_live_artifact",
            json!({"slug": "long-instruction", "title": "Too long", "type": "html", "refresh_instruction": "🦀".repeat(2001)}),
        ),
        p(
            "create_live_artifact",
            json!({"slug": "x".repeat(64), "title": "Boundary", "type": "html", "refresh_instruction": format!("\u{a0}{}\u{feff}", "🦀".repeat(2000))}),
        ),
        p(
            "add_artifact_data_source",
            json!({"artifact_id": A1, "name": "below", "kind": "http", "refresh_seconds": 29}),
        ),
        p(
            "add_artifact_data_source",
            json!({"artifact_id": A1, "name": "minimum", "kind": "http", "refresh_seconds": 30}),
        ),
        p(
            "add_artifact_data_source",
            json!({"artifact_id": A1, "name": "default", "kind": "http", "refresh_seconds": null, "config": null}),
        ),
        p(
            "update_live_artifact",
            json!({"id": A1, "css": null, "change_summary": "null-css"}),
        ),
        p("get_live_artifact", json!({"id": A1, "slug": "empty"})),
        p(
            "update_live_artifact",
            json!({"id": A1, "html_template": "", "css": "", "change_summary": "empty-body"}),
        ),
        p("get_live_artifact", json!({"id": A1})),
        p(
            "add_artifact_export",
            json!({"artifact_id": A1, "export_id": "a-Z_09", "tool_id": "art_export_csv"}),
        ),
        p(
            "add_artifact_export",
            json!({"artifact_id": A1, "export_id": "é", "tool_id": "art_export_csv"}),
        ),
    ];
    let node_root = seed_bundles();
    let from_node = node(&node_url, node_root.path(), &calls);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let node_answers = serde_json::from_value(from_node["answers"].clone()).unwrap();
    let node_snapshot = snapshot(
        node_answers,
        rows(&node_db).await,
        bundles(node_root.path()),
    );
    let root = seed_bundles();
    let db = PgPool::connect(&rust_url).await.unwrap();
    let answers = rust(&db, root.path(), &calls).await;
    assert_eq!(
        answers[0]["result"]["error"],
        "invalid slug (lowercase/digits/dashes, 1-64 chars)"
    );
    assert_eq!(
        answers[1]["result"]["error"],
        "refresh_instruction is longer than 4000 characters"
    );
    assert!(answers[2]["result"]["id"].is_string());
    assert_eq!(
        answers[3]["result"]["error"],
        "refresh_seconds must be a number ≥ 30"
    );
    assert_eq!(
        answers[7]["result"]["artifact"]["id"], A1,
        "id takes precedence over slug"
    );
    assert_eq!(answers[9]["result"]["version"]["html_template"], "");
    assert_eq!(answers[9]["result"]["version"]["css"], "");
    assert_eq!(
        answers[11]["result"]["error"],
        "export_id must match [a-zA-Z0-9_-]+"
    );
    let state = rows(&db).await;
    let sources = state["sources"].as_array().unwrap();
    assert_eq!(
        sources.iter().find(|s| s["name"] == "minimum").unwrap()["refresh_seconds"],
        30
    );
    assert_eq!(
        sources.iter().find(|s| s["name"] == "default").unwrap()["refresh_seconds"],
        300
    );
    assert_eq!(state["refresh"][0]["instruction"], "🦀".repeat(2000));
    assert_eq!(
        snapshot(answers, state, bundles(root.path())),
        node_snapshot
    );
}

/// Every mutator must reject invisible rows and read-only space members
/// before touching either the database, bundles or host services.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_mutators_preserve_isolation_and_refuse_viewers() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let root = seed_bundles();
    let before = rows(&db).await;
    let before_bundles = bundles(root.path());
    let host = Host::default();
    let mut calls = Vec::new();
    for (ctx, id) in [
        (json!({"userId": U1, "workspaceId": W2}), A1),
        (personal(), A2),
        (space("viewer"), A5),
    ] {
        for (tool, args) in [
            (
                "update_live_artifact",
                json!({"id": id, "title": "forbidden", "html_template": "changed"}),
            ),
            ("delete_live_artifact", json!({"id": id, "purge_now": true})),
            ("refresh_live_artifact", json!({"id": id})),
            (
                "add_artifact_data_source",
                json!({"artifact_id": id, "name": "new", "kind": "http"}),
            ),
            (
                "remove_artifact_data_source",
                json!({"artifact_id": id, "source_id": S1}),
            ),
            (
                "add_artifact_transform",
                json!({"artifact_id": id, "name": "new", "tool_id": "t", "input_name": "feed"}),
            ),
            (
                "remove_artifact_transform",
                json!({"artifact_id": id, "name": "new"}),
            ),
            (
                "add_artifact_widget",
                json!({"artifact_id": id, "slot": "new", "tool_id": "w"}),
            ),
            (
                "remove_artifact_widget",
                json!({"artifact_id": id, "slot": "new"}),
            ),
            (
                "add_artifact_export",
                json!({"artifact_id": id, "export_id": "new", "tool_id": "e"}),
            ),
            (
                "remove_artifact_export",
                json!({"artifact_id": id, "export_id": "new"}),
            ),
        ] {
            calls.push(op(ctx.clone(), tool, args));
        }
    }
    let answers = rust_with(&db, root.path(), host.clone(), &calls).await;
    assert_eq!(answers.len(), 33);
    for (i, answer) in answers.iter().enumerate() {
        let expected = if i < 22 {
            json!({"result": {"error": "not found"}})
        } else {
            json!({"error": "Your role (viewer) cannot write in this space"})
        };
        assert_eq!(*answer, expected, "{}", calls[i]);
    }
    assert_eq!(rows(&db).await, before);
    assert_eq!(bundles(root.path()), before_bundles);
    assert!(host.events.lock().unwrap().is_empty());
}

/// The unique index arbitrates concurrent claims; the losing caller gets
/// an actionable conflict and creates neither a second row nor host work.
/// Read timing is informational: no machine-speed threshold can flake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_slug_claims_and_read_benchmark() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let root = seed_bundles();
    let host = Host::default();
    let calls = vec![p(
        "create_live_artifact",
        json!({"slug": "racing", "title": "Race", "type": "html"}),
    )];
    let (left, right) = tokio::join!(
        rust_with(&db, root.path(), host.clone(), &calls),
        rust_with(&db, root.path(), host.clone(), &calls),
    );
    let answers = [&left[0]["result"], &right[0]["result"]];
    assert_eq!(answers.iter().filter(|a| a["id"].is_string()).count(), 1);
    let conflict = answers.iter().find(|a| a["code"] == "slug_taken").unwrap();
    assert_eq!(conflict["suggested_slug"], "racing-2");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM artifacts WHERE slug = 'racing'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        host.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.starts_with("created racing "))
            .count(),
        1
    );

    let reads = vec![p("get_live_artifact", json!({"id": A1})); 25];
    let started = std::time::Instant::now();
    let answers = rust(&db, root.path(), &reads).await;
    let elapsed = started.elapsed();
    assert_eq!(answers.len(), 25);
    for answer in &answers {
        assert_eq!(answer["result"]["artifact"]["id"], A1);
        assert_eq!(answer["result"]["sources"].as_array().unwrap().len(), 1);
    }
    eprintln!("artifact get benchmark: 25 complete reads in {elapsed:?}");
}
