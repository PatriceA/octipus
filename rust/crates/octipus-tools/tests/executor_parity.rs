//! Tool executor parity: the same filesystem calls run through Node's
//! registered `execute` (tests/executor-peer.ts: `BaseTool` checks and
//! `executeWithMiddleware`) and through [`octipus_tools::middleware::dispatch`],
//! each against its own copy of one seeded database and a fresh tree at the
//! same path. Answers, trees and the rows the calls write (`audit_log`,
//! `tool_actions`, `run_events`) must be equal.
//!
//! Covered: ALLOW by rule, by stored policy and by a policy condition; ASK
//! from the manifest (dangerous action), from an expired policy and from a
//! failed condition, all blocked for an unattended caller; DENY by policy
//! and by a shared workspace without space scope; the credential boundary;
//! missing parameters; the recovery journal (completed, not executed, a
//! pending uncertain action refused, one reviewed automatically); the run
//! log; and the output spill. `fixtures/executor.json` is Node's result,
//! recorded with `RECORD_EXECUTOR_FIXTURE=1`, so the check outlives src/.
//!
//! Needs Docker (label `octipus-rust-test=1`, removed on drop); the live
//! comparison also needs the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use octipus_tools::middleware::{Caller, DispatchError, dispatch};
use octipus_tools::permissions::Rules;
use octipus_tools::{Filesystem, ToolContext, ToolGroup, WorkspaceConfig, WorkspaceFs, spill};
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const U3: &str = "33333333-3333-4333-8333-333333333333";
const SHARED: &str = "44444444-4444-4444-8444-444444444444";
const S1: &str = "55555555-5555-4555-8555-555555555555";

/// The session folders' date (UTC, as both sides name them).
fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/executor.json")
}

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}'),
  ('33333333-3333-4333-8333-333333333333', 'u3', '{"autoApproveRecovery": true}');
INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('44444444-4444-4444-8444-444444444444', 'shared', 'Space', 'space', 'space');
INSERT INTO skill_permissions (id, user_id, skill_id, action, level, conditions, expires_at) VALUES
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', '22222222-2222-4222-8222-222222222222', 'filesystem', 'delete', 'DENY', '[]', NULL),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', '22222222-2222-4222-8222-222222222222', 'filesystem', 'write', 'ALLOW', '[{"type": "path_pattern", "value": "^notes/"}]', NULL),
  ('cccccccc-cccc-4ccc-8ccc-cccccccccccc', '22222222-2222-4222-8222-222222222222', 'filesystem', 'list', 'ALLOW', '[]', now() - interval '1 day'),
  ('dddddddd-dddd-4ddd-8ddd-dddddddddddd', '33333333-3333-4333-8333-333333333333', 'filesystem', 'delete', 'ALLOW', '[]', NULL);
INSERT INTO tool_actions (id, user_id, session_id, agent_id, tool_id, tool_name, argument_hash, status, created_at) VALUES
  ('66666666-6666-4666-8666-666666666666', '11111111-1111-4111-8111-111111111111', '55555555-5555-4555-8555-555555555555', 'agent-0', 'filesystem', 'filesystem__write_file', 'x', 'uncertain', '2026-11-26T10:00:00Z'),
  ('77777777-7777-4777-8777-777777777777', '33333333-3333-4333-8333-333333333333', '55555555-5555-4555-8555-555555555555', 'agent-0', 'shell', 'shell__run', 'y', 'started', '2026-11-26T10:00:01Z');
"#;

fn ops() -> Vec<Value> {
    let c = |user: &str| json!({ "userId": user });
    let s = |user: &str| json!({ "userId": user, "sessionId": S1 });
    let op =
        |ctx: Value, tool: &str, args: Value| json!({ "ctx": ctx, "tool": tool, "args": args });
    vec![
        op(c(U1), "read_file", json!({"path": "a.txt"})),
        op(
            c(U1),
            "write_file",
            json!({"path": "new.txt", "content": "x"}),
        ),
        op(c(U1), "delete_file", json!({"path": "a.txt"})),
        op(c(U1), "read_file", json!({"path": "/etc/hostname"})),
        op(
            c(U1),
            "write_file",
            json!({"path": "/etc/octipus-x", "content": "y"}),
        ),
        op(c(U1), "read_file", json!({})),
        op(
            c(U1),
            "write_file",
            json!({"path": "c.txt", "content": "{{ secret:k }}"}),
        ),
        op(c(U1), "nope_tool", json!({})),
        op(c(U2), "delete_file", json!({"path": "a.txt"})),
        op(
            c(U2),
            "write_file",
            json!({"path": "notes/x.md", "content": "n"}),
        ),
        op(
            c(U2),
            "write_file",
            json!({"path": "other.md", "content": "n"}),
        ),
        op(c(U2), "list_directory", json!({"path": "."})),
        op(
            json!({"userId": U1, "workspaceId": SHARED}),
            "read_file",
            json!({"path": "a.txt"}),
        ),
        op(
            s(U1),
            "write_file",
            json!({"path": "s.txt", "content": "s"}),
        ),
        op(s(U1), "read_file", json!({"path": "a.txt"})),
        op(s(U3), "delete_file", json!({"path": "a.txt"})),
        op(
            s(U3),
            "write_file",
            json!({"path": "u3.txt", "content": "after review"}),
        ),
        json!({ "ctx": c(U1), "spill": format!("{}{}", "h".repeat(50_000), "t".repeat(1_200)), "id": "call/1" }),
        json!({ "ctx": c(U1), "spill": "short", "id": "call_2" }),
    ]
}

struct World {
    _dir: tempfile::TempDir,
    root: String,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        Self { _dir: dir, root }
    }

    fn reset(&self) {
        for entry in std::fs::read_dir(&self.root).unwrap() {
            std::fs::remove_dir_all(entry.unwrap().path()).unwrap();
        }
        for user in [U1, U2, U3] {
            let f = PathBuf::from(format!(
                "{}/users/{user}/workspaces/default/files",
                self.root
            ));
            std::fs::create_dir_all(f.join("notes")).unwrap();
            std::fs::write(f.join("a.txt"), b"hi\n").unwrap();
        }
    }

    /// Every entry under the root: kind, bytes and mode.
    fn tree(&self) -> BTreeMap<String, String> {
        fn walk(base: &Path, p: &Path, out: &mut BTreeMap<String, String>) {
            use std::os::unix::fs::PermissionsExt;
            for e in std::fs::read_dir(p).unwrap() {
                let path = e.unwrap().path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let mode = meta.permissions().mode() & 0o777;
                if meta.is_dir() {
                    out.insert(rel, format!("dir {mode:o}"));
                    walk(base, &path, out);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    out.insert(
                        rel,
                        format!("file {mode:o} {}", String::from_utf8_lossy(&bytes)),
                    );
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(Path::new(&self.root), Path::new(&self.root), &mut out);
        out
    }

    fn config(&self) -> WorkspaceConfig {
        WorkspaceConfig {
            root_path: self.root.clone(),
            additional_paths: Vec::new(),
            session_folders: true,
        }
    }
}

fn node(world: &World, url: &str, ops: &[Value]) -> Vec<Value> {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/executor-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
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
        .env("DATABASE_URL", url)
        .env("WORKSPACE_PATH", &world.root)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "executor peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust(world: &World, db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let config = world.config();
    let group: Arc<dyn ToolGroup> = Arc::new(Filesystem::new(config.clone()));
    let rules = Rules::defaults();
    let mut answers = Vec::new();
    for op in ops {
        let c = &op["ctx"];
        let caller = Caller {
            agent_id: "agent-1".into(),
            user_id: c["userId"].as_str().unwrap().into(),
            session_id: c["sessionId"].as_str().unwrap_or_default().into(),
            workspace_id: c["workspaceId"].as_str().map(Into::into),
            role: "general".into(),
            root: false,
            attended: Some(false),
            trigger: "user".into(),
            metadata: serde_json::Map::new(),
            companion_maintenance: None,
            flow: None,
            environment: None,
            environment_now: None,
            space: None,
        };
        let ctx = ToolContext {
            agent_id: caller.agent_id.clone(),
            user_id: caller.user_id.clone(),
            session_id: caller.session_id.clone(),
            topic: None,
            role: "general".into(),
            project_path: None,
            workspace_segment: None,
            ..ToolContext::default()
        };
        if let Some(text) = op["spill"].as_str() {
            let fs = WorkspaceFs::for_agent(&config, &ctx).unwrap();
            let preview = spill::spill_tool_output(text, op["id"].as_str().unwrap(), &fs, None);
            answers.push(json!({ "spill": preview }));
            continue;
        }
        let args = op["args"].as_object().cloned().unwrap();
        answers.push(
            match dispatch(
                db,
                &rules,
                &group,
                op["tool"].as_str().unwrap(),
                &args,
                &caller,
                &ctx,
            )
            .await
            {
                Ok(result) => json!({ "result": result }),
                Err(DispatchError::NotExecuted(m)) => json!({ "notExecuted": node_text(m) }),
                Err(DispatchError::ApprovalBlocked(m)) => json!({ "blocked": m }),
                Err(DispatchError::RecoveryReview(m)) => json!({ "recovery": m }),
                Err(DispatchError::Failed(m)) => json!({ "error": m }),
            },
        );
    }
    answers
}

/// Known issue #83 (accepted deviation): Rust's credential refusal names the
/// matched argument, Node's does not. The one template op here writes it in
/// `content`; any other suffix is left in place and fails the comparison.
fn node_text(m: String) -> String {
    match m.strip_suffix(" Matched argument: content.") {
        Some(base) if base == octipus_tools::middleware::CREDENTIAL_REFUSAL => base.to_owned(),
        _ => m,
    }
}

/// The rows the calls wrote, without random ids and times.
async fn rows(db: &PgPool) -> Value {
    let q = |sql: &'static str| async move {
        sqlx::query_scalar::<_, String>(sql)
            .fetch_all(db)
            .await
            .unwrap()
    };
    json!({
        "audit": q(r#"SELECT concat_ws(' | ', user_id, action::text, resource_type,
                regexp_replace(resource_id, 'automatic-recovery:[0-9a-f-]+', 'automatic-recovery:*'),
                session_id::text, regexp_replace(regexp_replace(details::text, 'automatic-recovery:[0-9a-f-]+', 'automatic-recovery:*'),
                    '"(?!77777777)[0-9a-f]{8}-[0-9a-f-]{27}"', '"<new action>"', 'g'))
            FROM audit_log ORDER BY 1"#).await,
        "actions": q(r"SELECT concat_ws(' | ', user_id, session_id, agent_id, tool_id, tool_name, argument_hash, status,
                finished_at IS NOT NULL, reviewed_at IS NOT NULL,
                regexp_replace(coalesce(review_id, '-'), 'automatic-recovery:[0-9a-f-]+', 'automatic-recovery:*'))
            FROM tool_actions ORDER BY 1").await,
        "runEvents": q(r"SELECT concat_ws(' | ', run_id::text, subject::text, subject_id, event::text, (payload - 'durationMs')::text)
            FROM run_events ORDER BY seq").await,
    })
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
        let side = url.replace("/octipus", &format!("/{name}"));
        let db = PgPool::connect(&side).await.unwrap();
        sqlx::raw_sql(SEED).execute(&db).await.unwrap();
        db.close().await;
    }
    admin.close().await;
    (
        url.replace("/octipus", "/node_side"),
        url.replace("/octipus", "/rust_side"),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let world = World::new();
    let ops = ops();

    world.reset();
    let node_answers = node(&world, &node_url, &ops);
    let node_tree = world.tree();
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let node_rows = rows(&node_db).await;

    world.reset();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let rust_answers = rust(&world, &rust_db, &ops).await;
    let rust_tree = world.tree();
    let rust_rows = rows(&rust_db).await;

    assert_eq!(node_answers.len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_answers[i], node_answers[i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_eq!(rust_tree, node_tree, "the trees differ");
    assert_eq!(rust_rows, node_rows, "the written rows differ");

    let recorded = json!({ "answers": node_answers, "rows": node_rows });
    if std::env::var_os("RECORD_EXECUTOR_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&recorded).unwrap();
        std::fs::write(
            fixture(),
            format!(
                "{}\n",
                text.replace(&world.root, "<ROOT>")
                    .replace(&format!("{}-", today()), "<date>-")
            ),
        )
        .unwrap();
    }
    let fixture: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/executor.json (record with RECORD_EXECUTOR_FIXTURE=1)")
            .replace("<ROOT>", &world.root)
            .replace("<date>-", &format!("{}-", today())),
    )
    .unwrap();
    assert_eq!(
        fixture, recorded,
        "Node no longer gives the recorded answers"
    );
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let world = World::new();
    world.reset();
    let db = PgPool::connect(&rust_url).await.unwrap();
    let answers = rust(&world, &db, &ops()).await;
    let got = json!({ "answers": answers, "rows": rows(&db).await });
    let text = std::fs::read_to_string(fixture())
        .unwrap()
        .replace("<ROOT>", &world.root)
        .replace("<date>-", &format!("{}-", today()));
    assert_eq!(got, serde_json::from_str::<Value>(&text).unwrap());
}

/// The fixture exercises every outcome the test claims to cover.
#[test]
fn fixture_is_not_degenerate() {
    let f: Value = serde_json::from_str(&std::fs::read_to_string(fixture()).unwrap()).unwrap();
    let answers = f["answers"].as_array().unwrap();
    for key in ["result", "notExecuted", "blocked", "recovery", "spill"] {
        assert!(
            answers.iter().any(|a| a.get(key).is_some()),
            "no {key} answer"
        );
    }
    let text = f.to_string();
    for needle in [
        "authorizationSource\\\": \\\"rule",
        "permission:bbbbbbbb",
        "Permission expired",
        "A path is outside the permitted pattern",
        "Action is denied by policy",
        "no space scope",
        "automatic-recovery:*",
        "| completed |",
        "| not_executed |",
        "tool_call",
        "characters omitted",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

/// Whole-day/empty windows avoid dependence on the clock or local timezone.
/// Malformed rate policies must block even with filesystem(*) in the rules.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_condition_edges_match_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let world = World::new();
    world.reset();
    let ops = vec![json!({"ctx": {"userId": U2}, "tool": "read_file", "args": {"path": "a.txt"}})];
    for (condition, allowed, reason) in [
        (
            json!({"type": "time_window", "value": {"startHour": 0, "endHour": 24, "daysOfWeek": [0,1,2,3,4,5,6]}}),
            true,
            "",
        ),
        (
            json!({"type": "time_window", "value": {"startHour": 24, "endHour": 24}}),
            false,
            "Outside allowed time window",
        ),
        (
            json!({"type": "time_window", "value": {"startHour": 0, "endHour": 24, "daysOfWeek": []}}),
            false,
            "Outside allowed days",
        ),
        (
            json!({"type": "rate_limit", "value": null}),
            false,
            "Invalid rate_limit condition",
        ),
        (
            json!({"type": "rate_limit", "value": {"maxRequests": 0, "windowMs": 1000}}),
            false,
            "Invalid rate_limit condition",
        ),
        (
            json!({"type": "rate_limit", "value": {"maxRequests": 1, "windowMs": -1}}),
            false,
            "Invalid rate_limit condition",
        ),
        (
            json!({"type": "rate_limit", "value": {"maxRequests": "1", "windowMs": 1000}}),
            false,
            "Invalid rate_limit condition",
        ),
        (
            json!({"type": "unknown", "value": true}),
            false,
            "Unsupported permission condition: unknown",
        ),
    ] {
        for db in [&node_db, &rust_db] {
            sqlx::query("INSERT INTO skill_permissions (id, user_id, skill_id, action, level, conditions) VALUES ('99999999-9999-4999-8999-999999999999', $1::uuid, 'filesystem', 'read', 'ALLOW', $2::jsonb) ON CONFLICT (user_id, skill_id, action) DO UPDATE SET conditions = EXCLUDED.conditions")
                .bind(U2).bind(json!([condition]).to_string()).execute(db).await.unwrap();
        }
        let check = octipus_tools::permissions::check(
            &rust_db,
            &Rules::defaults(),
            &octipus_tools::permissions::Scope {
                user_id: U2.into(),
                ..Default::default()
            },
            "filesystem",
            "read",
            ops[0]["args"].as_object().unwrap(),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            check.level == octipus_tools::permissions::Level::Allow,
            allowed
        );
        if !allowed {
            assert!(
                check.reason.as_deref().unwrap().starts_with(reason),
                "{check:?}"
            );
        }
        let expected = node(&world, &node_url, &ops);
        let actual = rust(&world, &rust_db, &ops).await;
        assert_eq!(actual, expected, "condition {condition}");
        assert_eq!(actual[0].get("result").is_some(), allowed, "{actual:?}");
        if !allowed {
            assert!(
                actual[0]["blocked"].as_str().unwrap().contains(reason),
                "{reason}: {actual:?}"
            );
        }
    }
    assert_eq!(rows(&rust_db).await, rows(&node_db).await);
    let actions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tool_actions WHERE agent_id = 'agent-1'")
            .fetch_one(&rust_db)
            .await
            .unwrap();
    assert_eq!(
        actions, 0,
        "reads and refusals must not start recovery actions"
    );
}

/// Review findings of item 3e-2: Node's flagless `RegExp` reads UTF-16 code
/// units with ASCII `\\w`/`\\d` and rejects Rust-only syntax; `hour < bound`
/// coerces non-number bounds (`null` is 0, strings parse) instead of turning
/// them into `NaN`; a string `daysOfWeek` is searched as text; a null window
/// throws. Each case once let Rust allow what Node refused, or the reverse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pattern_and_coercion_edges_match_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let world = World::new();
    world.reset();
    // `Some(allowed)`: the Rust check's verdict; `None`: Node throws.
    for (condition, path, allowed) in [
        (
            json!({"type": "path_pattern", "value": "^[\\w.]+$"}),
            "a.txt",
            Some(true),
        ),
        (
            json!({"type": "path_pattern", "value": "^[\\w.]+$"}),
            "\u{e9}.txt",
            Some(false),
        ),
        (
            json!({"type": "path_pattern", "value": "^.\\.txt$"}),
            "\u{1f600}.txt",
            Some(false),
        ),
        (
            json!({"type": "path_pattern", "value": "^\\d\\.txt$"}),
            "\u{663}.txt",
            Some(false),
        ),
        (
            json!({"type": "path_pattern", "value": "(?i)^A"}),
            "a.txt",
            Some(false),
        ),
        (
            json!({"type": "time_window", "value": {"startHour": 0, "endHour": null}}),
            "a.txt",
            Some(false),
        ),
        (
            json!({"type": "time_window", "value": {"startHour": "24", "endHour": 24}}),
            "a.txt",
            Some(false),
        ),
        (
            json!({"type": "time_window", "value": {"startHour": 0, "endHour": []}}),
            "a.txt",
            Some(false),
        ),
        (
            json!({"type": "time_window", "value": {"startHour": " 0 ", "endHour": "24", "daysOfWeek": "0123456"}}),
            "a.txt",
            Some(true),
        ),
        (json!({"type": "time_window", "value": null}), "a.txt", None),
    ] {
        for db in [&node_db, &rust_db] {
            sqlx::query("INSERT INTO skill_permissions (id, user_id, skill_id, action, level, conditions) VALUES ('99999999-9999-4999-8999-999999999999', $1::uuid, 'filesystem', 'read', 'ALLOW', $2::jsonb) ON CONFLICT (user_id, skill_id, action) DO UPDATE SET conditions = EXCLUDED.conditions")
                .bind(U2).bind(json!([condition]).to_string()).execute(db).await.unwrap();
        }
        let ops = vec![json!({"ctx": {"userId": U2}, "tool": "read_file", "args": {"path": path}})];
        let check = octipus_tools::permissions::check(
            &rust_db,
            &Rules::defaults(),
            &octipus_tools::permissions::Scope {
                user_id: U2.into(),
                ..Default::default()
            },
            "filesystem",
            "read",
            ops[0]["args"].as_object().unwrap(),
            None,
            false,
        )
        .await;
        assert_eq!(
            check
                .as_ref()
                .ok()
                .map(|c| c.level == octipus_tools::permissions::Level::Allow),
            allowed,
            "condition {condition} on {path}: {check:?}"
        );
        let expected = node(&world, &node_url, &ops);
        let actual = rust(&world, &rust_db, &ops).await;
        assert_eq!(actual, expected, "condition {condition} on {path}");
        if allowed != Some(true) {
            assert!(actual[0].get("result").is_none(), "{actual:?}");
        }
    }
    assert_eq!(rows(&rust_db).await, rows(&node_db).await);
}

/// The write recheck must not spend a second rate token. A failed condition
/// must block before audit, recovery and filesystem side effects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limit_boundary_and_revalidation_match_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    for db in [&node_db, &rust_db] {
        sqlx::query("UPDATE skill_permissions SET conditions = $1::jsonb WHERE user_id = $2::uuid AND skill_id = 'filesystem' AND action = 'write'")
            .bind(json!([{"type": "rate_limit", "value": {"maxRequests": 1, "windowMs": 3_600_000}}]).to_string())
            .bind(U2).execute(db).await.unwrap();
    }
    let world = World::new();
    let ops = vec![
        json!({"ctx": {"userId": U2}, "tool": "write_file", "args": {"path": "rate.txt", "content": "first"}}),
        json!({"ctx": {"userId": U2}, "tool": "write_file", "args": {"path": "rate.txt", "content": "blocked"}}),
    ];
    world.reset();
    let expected = node(&world, &node_url, &ops);
    let expected_tree = world.tree();
    world.reset();
    let actual = rust(&world, &rust_db, &ops).await;
    // TTL is a live countdown; compare the contract and bounds, not which
    // second each independent database happened to be read in.
    let stable = |answers: &[Value]| {
        let mut answers = answers.to_vec();
        let message = answers[1]["blocked"].as_str().unwrap();
        let (prefix, retry) = message.split_once("; retry in ").unwrap();
        assert_eq!(prefix, "filesystem.write: Rate limit exceeded (1/3600s)");
        assert!((1..=3600).contains(&retry.strip_suffix('s').unwrap().parse::<i64>().unwrap()));
        answers[1]["blocked"] = Value::from(prefix);
        answers
    };
    assert_eq!(stable(&actual), stable(&expected));
    assert!(actual[0].get("result").is_some(), "{actual:?}");
    assert!(actual[1].get("blocked").is_some(), "{actual:?}");
    assert_eq!(world.tree(), expected_tree);
    assert_eq!(rows(&rust_db).await, rows(&node_db).await);
    let key = format!("ratecount:perm:rl:{U2}:filesystem:write");
    for db in [&node_db, &rust_db] {
        let count = octipus_db::kv::get(db, &key).await.unwrap();
        assert_eq!(
            count.as_deref(),
            Some("2"),
            "initial check and refused call only"
        );
        let ttl = octipus_db::kv::ttl(db, &key).await.unwrap();
        assert!((1..=3600).contains(&ttl), "rate window must expire: {ttl}");
    }
}
