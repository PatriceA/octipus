//! `loadRepoGraph` parity: the same owners run through Node's
//! `loadRepoGraph` (tests/repo-graph-peer.ts) and through
//! [`octipus_api::repo_graph::load_repo_graph`], against one migrated
//! database and one filesystem layout, under three path configurations:
//! an additional path, none (a removed root), and an additional path that
//! is a symlink to a directory of repos.
//!
//! The layout covers stored rows inside and outside the scan roots, a
//! removed repo, a repo below the first level, hidden and generated
//! children, a symlink to a sibling (kept), a symlink out of the root
//! (hidden), a workspace root that is itself a repo, another user's rows,
//! a personal workspace of another user, a space and a malformed id.
//!
//! `fixtures/repo_graph.json` is Node's result, recorded with
//! `RECORD_REPO_GRAPH_FIXTURE=1`, so the check outlives src/. Needs Docker
//! (label `octipus-rust-test=1`, removed on drop); the live comparison also
//! needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::type_complexity
)]

mod common;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use octipus_api::pipeline::Failure;
use octipus_api::repo_graph::{WorkspacePaths, load_repo_graph};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "99999999-9999-4999-8999-999999999991";
const W2: &str = "99999999-9999-4999-8999-999999999992";
const SPACE: &str = "99999999-9999-4999-8999-999999999993";

struct Env {
    _pg: common::Pg,
    db: PgPool,
    url: String,
    /// The canonical temp root: `data/`, `extra/`, `extra-link`, `outside/`.
    root: tempfile::TempDir,
}

impl Env {
    fn base(&self) -> PathBuf {
        self.root.path().canonicalize().unwrap()
    }

    /// The three configurations: (`WORKSPACE_ADDITIONAL_PATHS`, label).
    fn configs(&self) -> Vec<(Vec<String>, &'static str)> {
        let base = self.base();
        vec![
            (vec![s(&base.join("extra"))], "additional"),
            (vec![], "removed root"),
            (vec![s(&base.join("extra-link"))], "symlinked root"),
        ]
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/repo_graph.json")
}

fn owners() -> Vec<(&'static str, Option<&'static str>)> {
    vec![
        (U1, None),
        (U1, Some(W1)),
        (U2, None),
        (U1, Some("")),
        (U1, Some(W2)),
        (U1, Some(SPACE)),
        (U1, Some("not-a-uuid")),
    ]
}

fn mkdir(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
}

fn touch(p: &Path, content: &str) {
    mkdir(p.parent().unwrap());
    std::fs::write(p, content).unwrap();
}

async fn env() -> Env {
    let (pg, url, db) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    let u1 = base.join(format!("data/users/{U1}/workspaces/default/files"));
    let w1 = base.join(format!("data/users/{U1}/workspaces/w1/files"));
    let u2 = base.join(format!("data/users/{U2}/workspaces/default/files"));
    let extra = base.join("extra");
    let outside = base.join("outside");

    mkdir(&u1.join("alpha/.git"));
    symlink(u1.join("alpha"), u1.join("alias")).unwrap();
    touch(&u1.join("nested/deep/package.json"), "{}");
    mkdir(&u1.join(".hidden/.git"));
    touch(&u1.join("node_modules/pkg/package.json"), "{}");
    mkdir(&u1.join("plain"));
    touch(&outside.join("gamma/Cargo.toml"), "");
    symlink(outside.join("gamma"), u1.join("out-link")).unwrap();
    touch(&extra.join("beta/package.json"), "{}");
    touch(&extra.join("beta2/package.json"), "{}");
    symlink(&extra, base.join("extra-link")).unwrap();
    mkdir(&w1.join(".git"));
    touch(&w1.join("delta/go.mod"), "");
    mkdir(&u2.join("eps/.git"));

    // (id, user, root, name, package, dependency on)
    let repos: [(&str, &str, PathBuf, &str, Option<&str>, Option<&str>); 15] = [
        (
            "a0000000-0000-4000-8000-000000000001",
            U1,
            u1.join("alpha"),
            "alpha",
            Some("alpha-pkg"),
            Some("beta-pkg"),
        ),
        (
            "a0000000-0000-4000-8000-000000000002",
            U1,
            u1.join("alias"),
            "alias",
            None,
            Some("alpha-pkg"),
        ),
        (
            "a0000000-0000-4000-8000-000000000003",
            U1,
            u1.join("gone"),
            "gone",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-000000000004",
            U1,
            u1.join("nested/deep"),
            "deep",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-000000000005",
            U1,
            u1.join(".hidden"),
            "hidden",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-000000000006",
            U1,
            u1.join("node_modules/pkg"),
            "pkg",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-000000000007",
            U1,
            u1.join("plain"),
            "plain",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-000000000008",
            U1,
            u1.join("out-link"),
            "out-link",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-000000000009",
            U1,
            outside.join("gamma"),
            "gamma",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-00000000000a",
            U1,
            extra.join("beta"),
            "beta",
            Some("beta-pkg"),
            None,
        ),
        (
            "a0000000-0000-4000-8000-00000000000b",
            U1,
            extra.join("beta2"),
            "beta2",
            Some("beta-pkg"),
            None,
        ),
        (
            "a0000000-0000-4000-8000-00000000000c",
            U1,
            w1.clone(),
            "w1-root",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-00000000000d",
            U1,
            w1.join("delta"),
            "delta",
            None,
            Some("alpha-pkg"),
        ),
        (
            "a0000000-0000-4000-8000-00000000000e",
            U2,
            u2.join("eps"),
            "eps",
            None,
            None,
        ),
        (
            "a0000000-0000-4000-8000-00000000000f",
            U2,
            u1.join("alpha"),
            "alpha-of-u2",
            None,
            None,
        ),
    ];
    sqlx::raw_sql(AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('{U1}', 'u1'), ('{U2}', 'u2');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
           ('{W1}', '{U1}', 'personal', 'W1', 'w1', 'w1'),
           ('{W2}', '{U2}', 'personal', 'W2', 'w2', 'w2');
         INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('{SPACE}', 'shared', 'Space', 'space', 'space');"
    )))
    .execute(&db)
    .await
    .unwrap();
    // One base instant for every row: `now()` per insert drifts by more than
    // the one-second spacing under full-gate load and swaps `updated_at`
    // order (alias before alpha).
    let base: String = sqlx::query_scalar("SELECT now()::text")
        .fetch_one(&db)
        .await
        .unwrap();
    for (n, (id, user, path, name, package, dep)) in repos.into_iter().enumerate() {
        let deps = dep.map_or_else(
            || json!([]),
            |d| json!([{ "name": d, "version": "^1.0.0", "manifest": "package.json" }]),
        );
        sqlx::query(
            "INSERT INTO workspace_repos (id, user_id, name, root_path, package_name, dependencies, updated_at)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::jsonb, $8::timestamptz - make_interval(secs => $7))",
        )
        .bind(id)
        .bind(user)
        .bind(name)
        .bind(s(&path))
        .bind(package)
        .bind(deps.to_string())
        .bind(f64::from(u32::try_from(n).unwrap()))
        .bind(&base)
        .execute(&db)
        .await
        .unwrap();
    }
    Env {
        _pg: pg,
        db,
        url,
        root,
    }
}

fn node(env: &Env, additional: &[String]) -> Vec<Value> {
    let root = common::repo();
    let home = tempfile::tempdir().unwrap();
    let owners: Vec<Value> = owners()
        .into_iter()
        .map(|(u, w)| json!({ "userId": u, "workspaceId": w }))
        .collect();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-api/tests/repo-graph-peer.ts"))
        .arg(Value::Array(owners).to_string())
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
        .env("DATABASE_URL", &env.url)
        .env("WORKSPACE_PATH", env.base().join("data"))
        .env("WORKSPACE_ADDITIONAL_PATHS", additional.join(","))
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "repo graph peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust(env: &Env, additional: &[String]) -> Vec<Value> {
    let paths = WorkspacePaths {
        root: s(&env.base().join("data")),
        additional: additional.to_vec(),
    };
    let mut answers = Vec::new();
    for (user, workspace) in owners() {
        answers.push(
            match load_repo_graph(&env.db, &paths, user, workspace).await {
                Ok(g) => json!({
                    "repos": g.repos.iter().map(|r| json!({ "id": r.id, "name": r.name })).collect::<Vec<_>>(),
                    "edges": g.edges.iter().map(|e| json!({ "from": e.from, "to": e.to, "via": e.via, "version": e.version })).collect::<Vec<_>>(),
                    "ambiguousPackages": g.ambiguous_packages,
                }),
                Err(Failure::Internal(message) | Failure::Validation(message)) => {
                    json!({ "error": message })
                }
            },
        );
    }
    answers
}

async fn rust_all(env: &Env) -> Value {
    let mut out = serde_json::Map::new();
    for (additional, label) in env.configs() {
        out.insert(label.into(), Value::Array(rust(env, &additional).await));
    }
    Value::Object(out)
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/repo_graph.json (record with RECORD_REPO_GRAPH_FIXTURE=1)"),
    )
    .unwrap()
}

fn names(answer: &Value) -> Vec<&str> {
    answer["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let env = env().await;
    let mut node_all = serde_json::Map::new();
    for (additional, label) in env.configs() {
        node_all.insert(label.into(), Value::Array(node(&env, &additional)));
    }
    let node_all = Value::Object(node_all);
    let rust_all = rust_all(&env).await;
    for (_, label) in env.configs() {
        for (i, owner) in owners().iter().enumerate() {
            assert_eq!(
                rust_all[label][i], node_all[label][i],
                "{label}: owner {owner:?} differs"
            );
        }
    }
    // Not vacuous: the visible sets are the ones the layout was built for.
    assert_eq!(
        names(&node_all["additional"][0]),
        ["alpha", "alias", "beta", "beta2"]
    );
    assert_eq!(names(&node_all["removed root"][0]), ["alpha", "alias"]);
    assert_eq!(
        names(&node_all["symlinked root"][0]),
        ["alpha", "alias", "beta", "beta2"]
    );
    assert_eq!(
        names(&node_all["additional"][1]),
        ["beta", "beta2", "w1-root", "delta"]
    );
    assert_eq!(names(&node_all["additional"][2]), ["eps"]);
    if std::env::var_os("RECORD_REPO_GRAPH_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&node_all).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_eq!(
        recorded(),
        node_all,
        "Node no longer gives the recorded answers"
    );
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let env = env().await;
    assert_eq!(rust_all(&env).await, recorded());
}

/// A read must not provision the files root, even for a loaded workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_workspace_root_returns_an_empty_graph_without_creating_directories() {
    let env = env().await;
    let paths = WorkspacePaths {
        root: s(&env.base().join("data")),
        additional: vec![],
    };
    let root = env
        .base()
        .join(format!("data/users/{U2}/workspaces/w2/files"));
    assert!(!root.exists());
    let graph = load_repo_graph(&env.db, &paths, U2, Some(W2))
        .await
        .unwrap();
    assert!(graph.repos.is_empty());
    assert!(graph.nodes.is_empty());
    assert!(graph.edges.is_empty());
    assert!(graph.ambiguous_packages.is_empty());
    assert!(!root.exists(), "loading must not provision a workspace");
    // Default and explicit empty workspace ids must keep the same scope.
    let default = load_repo_graph(&env.db, &paths, U2, None).await.unwrap();
    let empty = load_repo_graph(&env.db, &paths, U2, Some(""))
        .await
        .unwrap();
    assert_eq!(default.repos.len(), 1);
    assert_eq!(default.repos[0].id, empty.repos[0].id);
}

/// Keep stored values (including milliseconds and nullable fields), and
/// derive graph nodes from exactly the rows visible to this workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_metadata_and_nodes_survive_loading() {
    let env = env().await;
    sqlx::query(
        "UPDATE workspace_repos SET remote_url = 'https://example.test/alpha.git',
         default_branch = 'trunk', kind = 'library', languages = ARRAY['Rust', 'TypeScript']::text[],
         repo_map = 'stored map', has_agents_md = true,
         last_scanned_at = '2026-01-02T03:04:05.123Z'::timestamptz
         WHERE id = 'a0000000-0000-4000-8000-000000000001'",
    )
    .execute(&env.db)
    .await
    .unwrap();
    let paths = WorkspacePaths {
        root: s(&env.base().join("data")),
        additional: vec![],
    };
    let graph = load_repo_graph(&env.db, &paths, U1, None).await.unwrap();
    assert_eq!(graph.repos.len(), 2);
    let alpha = &graph.repos[0];
    assert_eq!(alpha.name, "alpha");
    assert_eq!(
        alpha.root_path,
        s(&env
            .base()
            .join(format!("data/users/{U1}/workspaces/default/files/alpha")))
    );
    assert_eq!(
        alpha.remote_url.as_deref(),
        Some("https://example.test/alpha.git")
    );
    assert_eq!(alpha.default_branch.as_deref(), Some("trunk"));
    assert_eq!(alpha.kind, "library");
    assert_eq!(alpha.languages, ["Rust", "TypeScript"]);
    assert_eq!(alpha.package_name.as_deref(), Some("alpha-pkg"));
    assert_eq!(alpha.map_text.as_deref(), Some("stored map"));
    assert!(alpha.has_agents_md);
    assert_eq!(
        alpha.last_scanned_at.as_deref(),
        Some("2026-01-02T03:04:05.123Z")
    );
    let alias = &graph.repos[1];
    assert!(alias.remote_url.is_none());
    assert!(alias.default_branch.is_none());
    assert!(alias.package_name.is_none());
    assert!(alias.map_text.is_none());
    assert!(alias.last_scanned_at.is_none());
    assert_eq!(graph.nodes.len(), graph.repos.len());
    for (node, repo) in graph.nodes.iter().zip(&graph.repos) {
        assert_eq!(node.id, repo.id);
        assert_eq!(node.name, repo.name);
        assert_eq!(node.package_name, repo.package_name);
        assert_eq!(node.dependencies.len(), repo.dependencies.len());
        for (actual, expected) in node.dependencies.iter().zip(&repo.dependencies) {
            assert_eq!(actual.name, expected.name);
            assert_eq!(actual.version, expected.version);
            assert_eq!(actual.manifest, expected.manifest);
        }
    }
    assert_eq!(graph.edges.len(), 1);
    assert_eq!(graph.edges[0].from, alias.id);
    assert_eq!(graph.edges[0].to, alpha.id);
    assert!(graph.ambiguous_packages.is_empty());
}

/// A stored row and a symlink cannot keep a repo visible after its marker
/// disappears. Compare changed state live, without rewriting the fixture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_repository_markers_and_dangling_links_match_node() {
    let env = env().await;
    let files = env
        .base()
        .join(format!("data/users/{U1}/workspaces/default/files"));
    symlink(files.join("missing-target"), files.join("dangling")).unwrap();
    sqlx::query(
        "INSERT INTO workspace_repos (user_id, name, root_path)
         VALUES ($1::uuid, 'dangling', $2)",
    )
    .bind(U1)
    .bind(s(&files.join("dangling")))
    .execute(&env.db)
    .await
    .unwrap();
    std::fs::rename(files.join("alpha/.git"), files.join("alpha/former-git")).unwrap();
    for (additional, label) in env.configs() {
        let expected = node(&env, &additional);
        assert_eq!(rust(&env, &additional).await, expected, "{label}");
        assert!(
            !names(&expected[0])
                .iter()
                .any(|name| { ["alpha", "alias", "dangling"].contains(name) })
        );
    }
}

/// Diagnostic benchmark: fixed isolated data and correctness checks on every
/// sample. No wall-clock threshold, which would flake under concurrent lanes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_load_latency_sample() {
    let env = env().await;
    let paths = WorkspacePaths {
        root: s(&env.base().join("data")),
        additional: vec![s(&env.base().join("extra"))],
    };
    let mut samples = Vec::new();
    for _ in 0..32 {
        let start = std::time::Instant::now();
        let graph = load_repo_graph(&env.db, &paths, U1, None).await.unwrap();
        samples.push(start.elapsed());
        assert_eq!(
            graph
                .repos
                .iter()
                .map(|repo| repo.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "alias", "beta", "beta2"]
        );
    }
    samples.sort_unstable();
    eprintln!(
        "load_repo_graph: 32 samples, 15 stored rows; min={:?} median={:?} max={:?}",
        samples[0], samples[16], samples[31]
    );
}
