#![allow(clippy::unwrap_used, clippy::expect_used)] // tests: a panic fails the test

//! KI #67: a collector run against Postgres, a local Git repository and a
//! fake connection: refs, ranges, pairs and patch equivalence from Git,
//! offset-paginated and key-expanded GETs through the approved connection
//! (masked), and audit refs fetched through the Connection Git broker (a
//! refused credential recorded as a failed fetch).

use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path as UrlPath, RawQuery};
use axum::http::{HeaderMap, StatusCode};
use octipus_core::config::Env;
use octipus_tools::egress_proxy::{EgressKey, HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER};
use serde_json::{Value, json};

use super::rc_tests::{MASTER, app, vault_row};
use super::tests::{USER, grant, seed, send, start_pg_as};
use super::{mint_host_token, now_ms};

const SECRET: &str = "collector-s3cret-token";

/// `git upload-pack --stateless-rpc` over `repo`: the smart-HTTP upstream.
fn upload_pack(repo: &Path, advertise: bool, input: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut cmd = std::process::Command::new("git");
    cmd.args(["upload-pack", "--stateless-rpc"]);
    if advertise {
        cmd.arg("--advertise-refs");
    }
    let mut child = cmd
        .arg(repo)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    if !advertise {
        return out.stdout;
    }
    let mut body = b"001e# service=git-upload-pack\n0000".to_vec();
    body.extend(out.stdout);
    body
}

/// `/api/search?startAt&maxResults` over three issues (total 3),
/// `/api/issue/{keys}` echoing each key with the bearer it was sent, and
/// `/api/demo.git` serving `upstream` over smart HTTP behind the bearer.
#[allow(clippy::too_many_lines)] // one fake upstream, all its routes
async fn tracker(seen: Arc<Mutex<Vec<String>>>, upstream: std::path::PathBuf) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let auth_ok = |h: &HeaderMap| {
        h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&*format!("Bearer {SECRET}"))
    };
    let s1 = Arc::clone(&seen);
    let up = upstream.clone();
    let git_router = Router::new()
        .route(
            "/api/demo.git/info/refs",
            axum::routing::get(move |h: HeaderMap| {
                let up = up.clone();
                async move {
                    if !auth_ok(&h) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            [("content-type", "text/plain")],
                            Vec::new(),
                        );
                    }
                    (
                        StatusCode::OK,
                        [(
                            "content-type",
                            "application/x-git-upload-pack-advertisement",
                        )],
                        upload_pack(&up, true, b""),
                    )
                }
            }),
        )
        .route(
            "/api/demo.git/git-upload-pack",
            axum::routing::post(move |h: HeaderMap, body: axum::body::Bytes| {
                let up = upstream.clone();
                async move {
                    if !auth_ok(&h) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            [("content-type", "text/plain")],
                            Vec::new(),
                        );
                    }
                    assert!(
                        h.get("content-encoding").is_none(),
                        "a gzip body reached the fake"
                    );
                    (
                        StatusCode::OK,
                        [("content-type", "application/x-git-upload-pack-result")],
                        upload_pack(&up, false, &body),
                    )
                }
            }),
        );
    let router = Router::new()
        .merge(git_router)
        .route(
            "/api/search",
            axum::routing::get(move |h: HeaderMap, RawQuery(q): RawQuery| {
                let seen = Arc::clone(&s1);
                async move {
                    let q = q.unwrap_or_default();
                    seen.lock().unwrap().push(format!("search?{q}"));
                    if !auth_ok(&h) {
                        return (StatusCode::UNAUTHORIZED, axum::Json(json!({})));
                    }
                    let start: usize = q
                        .split('&')
                        .find_map(|p| p.strip_prefix("startAt="))
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0);
                    let all = ["DEV-1", "DEV-2", "DEV-3"];
                    let page: Vec<Value> = all
                        .iter()
                        .skip(start)
                        .take(2)
                        .map(|k| json!({"key": k}))
                        .collect();
                    (
                        StatusCode::OK,
                        axum::Json(json!({"total": 3, "issues": page})),
                    )
                }
            }),
        )
        .route(
            "/api/issue/{keys}",
            axum::routing::get(move |h: HeaderMap, UrlPath(keys): UrlPath<String>| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push(format!("issue/{keys}"));
                    let items: Vec<Value> = keys
                        .split(',')
                        .map(|k| json!({"key": k, "echo": SECRET}))
                        .collect();
                    let code = if auth_ok(&h) {
                        StatusCode::OK
                    } else {
                        StatusCode::UNAUTHORIZED
                    };
                    (code, axum::Json(json!({"issues": items})))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, router).await });
    origin
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@x",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, one whole run
async fn collector_runs_collect_git_and_paginated_connection_evidence() {
    let (_pg, pool) = start_pg_as("plugin-host-collector").await;
    seed(&pool).await;
    // A repository: base, then `feature` (two commits, DEV-7 named) and
    // `release` carrying one of them cherry-picked.
    let dir = std::env::temp_dir().join(format!("octipus-collector-run-{}", std::process::id()));
    let repo = dir.join("demo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(repo.join("b.txt"), "b\n").unwrap();
    git(&repo, &["add", "."]);
    git(
        &repo,
        &[
            "commit",
            "-q",
            "-m",
            "DEV-7: add b",
            "-m",
            "Body for OPS-9 and DEV-7.",
        ],
    );
    let picked = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("c.txt"), "c\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "add c"]);
    git(&repo, &["checkout", "-q", "-b", "release", "main"]);
    std::fs::write(repo.join("d.txt"), "d\n").unwrap();
    git(&repo, &["add", "."]);
    // A signed commit: showing its signature starts the repository's program.
    let (signer, marker) = (dir.join("signer"), dir.join("ran"));
    std::fs::write(
        &signer,
        format!(
            // It reads the payload first, as gpg does: git fails the commit
            // when the signer has exited before the payload is written.
            "#!/bin/sh\necho \"$@\" >>'{}'\ncat >/dev/null\necho SIGNATURE\necho '[GNUPG:] SIG_CREATED ' >&2\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&signer, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    git(&repo, &["config", "gpg.format", "openpgp"]);
    git(&repo, &["config", "gpg.program", signer.to_str().unwrap()]);
    git(&repo, &["config", "log.showSignature", "true"]);
    git(&repo, &["commit", "-q", "-S", "-m", "release prep"]);
    std::fs::remove_file(&marker).unwrap();
    git(&repo, &["cherry-pick", &picked]);
    let root = std::fs::canonicalize(&dir)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let repo_path = format!("{root}/demo");
    // The upstream: main one commit ahead of the local repository.
    let upstream =
        std::env::temp_dir().join(format!("octipus-collector-upstream-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&upstream);
    git(
        &dir,
        &[
            "clone",
            "-q",
            "--no-local",
            &repo_path,
            upstream.to_str().unwrap(),
        ],
    );
    git(&upstream, &["checkout", "-q", "main"]);
    std::fs::write(upstream.join("e.txt"), "e\n").unwrap();
    git(&upstream, &["add", "."]);
    git(&upstream, &["commit", "-q", "-m", "upstream only"]);
    let ahead = git(&upstream, &["rev-parse", "HEAD"]);

    // The transfer updates refs in the repository, which starts this hook.
    let hook = repo.join(".git/hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::copy(&signer, &hook).unwrap();
    git(
        &repo,
        &[
            "config",
            "core.hooksPath",
            hook.parent().unwrap().to_str().unwrap(),
        ],
    );
    // One that takes objects from a folder of the environment which the
    // admin did not approve for the plugin.
    let private = dir.with_extension("private");
    std::fs::create_dir_all(&private).unwrap();
    git(&private, &["init", "-q"]);
    let borrows = dir.join("borrows");
    std::fs::create_dir_all(&borrows).unwrap();
    git(&borrows, &["init", "-q"]);
    let objects = format!("{}\n", private.join(".git/objects").display());
    std::fs::write(borrows.join(".git/objects/info/alternates"), objects).unwrap();

    let seen = Arc::new(Mutex::new(Vec::new()));
    let origin = tracker(Arc::clone(&seen), upstream.clone()).await;
    let file = dir.join("credential-connections.json");
    let http = |origin: &str| {
        json!({"origin": origin, "auth": {"type": "bearer"}, "allowInsecureHttp": true, "pathPrefix": "/api",
               "methods": ["GET", "POST"], "git": true, "repositoryRoots": [root]})
    };
    let profiles = json!([
        {"id": "tracker", "userId": USER, "workspaceId": null, "credential": "tracker-token", "http": http(&origin)},
        {"id": "stale", "userId": USER, "workspaceId": null, "credential": "stale-token", "http": http(&origin)}
    ]);
    std::fs::write(&file, profiles.to_string()).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    vault_row(&pool, "tracker-token", SECRET, &json!({})).await;
    vault_row(&pool, "stale-token", "revoked-s3cret", &json!({})).await;
    let envs = json!([{"id": "env1", "name": "Host", "userId": USER, "backend": "host", "enabled": true, "roots": [root, private]}]);
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', $1, 'json', 'security')")
        .bind(envs.to_string())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE plugin_packages SET settings = $1::jsonb WHERE name = 'host-demo'")
        .bind(json!({"collector_roots": root, "collector_protection_level": "1", "collector_connections": "tracker,stale"}).to_string())
        .execute(&pool)
        .await
        .unwrap();
    let mut env = Env::new();
    env.insert("MASTER_KEY".into(), MASTER.into());
    env.insert(
        "OCTIPUS_CONNECTIONS_FILE".into(),
        file.to_str().unwrap().into(),
    );
    let app = app(pool.clone(), env);
    let key = EgressKey::register("host-demo");
    let (token, _) = mint_host_token(
        grant("host-demo", USER, &["repos:collect"]),
        30_000,
        now_ms(),
    )
    .unwrap();
    let bearer = format!("Bearer {token}");
    let h = [
        (HOST_API_EGRESS_HEADER, "host-demo"),
        (HOST_API_EGRESS_KEY_HEADER, key.key()),
        ("authorization", bearer.as_str()),
    ];

    for (name, wanted) in [("demo", None), ("borrows", Some("outside the folders"))] {
        let uri = format!(
            "/api/plugin-host/collector/repositories?environmentId=env1&root={root}&repository={root}/{name}"
        );
        let (s, b, _) = send(&app, "GET", &uri, None, &h, "10.9.6.1").await;
        assert_eq!(s == StatusCode::OK, wanted.is_none(), "{b}");
        assert!(b.to_string().contains(wanted.unwrap_or("release")), "{b}");
    }

    let request = json!({
        "environmentId": "env1",
        "title": "Release audit",
        "repos": [
            {"key": "demo", "path": repo_path, "baseline": {"name": "base", "sha": base},
             "refs": [{"name": "feature", "branch": "feature"}, {"name": "release", "localRef": "refs/heads/release"}]},
            {"key": "fetched", "path": repo_path, "fetch": {"connection": "tracker", "remotePath": "/api/demo.git"},
             "baseline": {"name": "base", "sha": base}, "refs": [{"name": "main", "branch": "main"}]},
            {"key": "denied", "path": repo_path, "fetch": {"connection": "stale", "remotePath": "/api/demo.git"},
             "baseline": {"name": "base", "sha": base}, "refs": [{"name": "release", "branch": "release"}]}
        ],
        "http": [
            {"id": "search", "connection": "tracker", "path": "/api/search",
             "pagination": {"type": "offset", "itemsPointer": "/issues", "startParam": "startAt", "limitParam": "maxResults", "limit": 2, "totalPointer": "/total"}},
            {"id": "issues", "connection": "tracker", "path": "/api/issue/{keys}",
             "pagination": {"type": "none", "itemsPointer": "/issues"},
             "expand": {"projects": ["DEV", "OPS"], "from": {"source": "commits"}}}
        ]
    });
    let (s, b, _) = send(
        &app,
        "POST",
        "/api/plugin-host/collector/runs",
        Some(&request),
        &h,
        "10.9.6.1",
    )
    .await;
    assert_eq!(
        (s, b["status"].as_str()),
        (StatusCode::OK, Some("running")),
        "{b}"
    );
    let id = b["id"].as_str().unwrap().to_owned();

    let deadline = std::time::Instant::now() + std::time::Duration::from_mins(1);
    let view = loop {
        let (s, v, _) = send(
            &app,
            "GET",
            &format!("/api/plugin-host/collector/runs/{id}"),
            None,
            &h,
            "10.9.6.1",
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        if v["status"] != json!("running") {
            break v;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the run never finished: {v}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    assert_eq!(
        (view["status"].as_str(), view["title"].as_str()),
        (Some("done"), Some("Release audit")),
        "{view}"
    );
    let ev = &view["evidence"];
    let demo = &ev["repos"][0];
    assert_eq!(demo["shallow"], json!(false));
    assert_eq!(
        demo["refs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["status"].clone(), r["source"].clone()))
            .collect::<Vec<_>>(),
        [(json!("ok"), json!("local")), (json!("ok"), json!("local"))]
    );
    assert_eq!(demo["baseline"]["source"], json!("sha"));
    let ranges = demo["ranges"].as_array().unwrap();
    assert_eq!(ranges[0]["commits"].as_array().unwrap().len(), 2, "{demo}");
    assert_eq!(ranges[0]["commits"][1]["subject"], json!("DEV-7: add b"));
    assert_eq!(ranges[0]["baselineIsAncestor"], json!(true));
    let pair = &demo["pairs"][0];
    assert_eq!(
        (
            pair["a"].as_str(),
            pair["b"].as_str(),
            &pair["aInB"],
            &pair["bInA"]
        ),
        (
            Some("feature"),
            Some("release"),
            &json!(false),
            &json!(false)
        )
    );
    assert_eq!((&pair["onlyInA"], &pair["onlyInB"]), (&json!(2), &json!(2)));
    assert_eq!(pair["changedFiles"], json!(["c.txt", "d.txt"]));
    // The cherry-picked commit is patch-equivalent on the other side.
    let eq: Vec<bool> = pair["cherryAtoB"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["equivalent"].as_bool().unwrap())
        .collect();
    assert_eq!(eq.iter().filter(|e| **e).count(), 1, "{pair}");
    assert_eq!(demo["complete"], json!(true), "{demo}");
    // KI #67 review: the audit ref is refreshed through the approved
    // connection: the upstream commit, under the audit-only ref.
    let fetched = &ev["repos"][1];
    assert_eq!(
        (
            fetched["fetches"][0]["ok"].clone(),
            fetched["refs"][0]["status"].clone(),
            fetched["refs"][0]["source"].clone(),
            fetched["refs"][0]["sha"].clone()
        ),
        (json!(true), json!("ok"), json!("fetched"), json!(ahead)),
        "{fetched}"
    );
    assert_eq!(
        git(
            &repo,
            &["rev-parse", "refs/remotes/octipus-audit/heads/main"]
        ),
        ahead
    );
    // A refused credential is a failed fetch, its state unknown, masked.
    let denied = &ev["repos"][2];
    assert_eq!(
        (
            denied["fetches"][0]["ok"].clone(),
            denied["refs"][0]["status"].clone()
        ),
        (json!(false), json!("fetch_failed")),
        "{denied}"
    );
    let why = denied["fetches"][0]["error"].as_str().unwrap();
    assert!(why.contains("upstream HTTP 401"), "{why}");
    assert!(!why.contains("revoked-s3cret"), "{why}");
    assert_eq!(denied["complete"], json!(false));

    let search = &ev["http"][0];
    assert_eq!(
        (
            search["pages"].clone(),
            search["total"].clone(),
            search["complete"].clone()
        ),
        (json!(2), json!(3), json!(true)),
        "{search}"
    );
    assert_eq!(search["items"].as_array().unwrap().len(), 3);
    let issues = &ev["http"][1];
    assert_eq!(issues["keys"], json!(["DEV-7", "OPS-9"]));
    assert_eq!(issues["items"][0]["key"], json!("DEV-7"));
    // Credential values never reach the evidence.
    assert!(!ev.to_string().contains(SECRET), "{issues}");
    assert_eq!(ev["complete"], json!(false));
    let calls = seen.lock().unwrap().clone();
    assert_eq!(
        calls,
        [
            "search?startAt=0&maxResults=2",
            "search?startAt=2&maxResults=2",
            "issue/DEV-7,OPS-9"
        ]
    );

    // A second run of the same plugin is admitted once the first finished;
    // an unapproved connection is refused up front and queues nothing.
    let bad = json!({"environmentId": "env1", "http": [{"id": "x", "connection": "other", "path": "/api/x", "pagination": {"type": "none", "itemsPointer": ""}}]});
    let (s, b, _) = send(
        &app,
        "POST",
        "/api/plugin-host/collector/runs",
        Some(&bad),
        &h,
        "10.9.6.1",
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("connection_not_approved")),
        "{b}"
    );
    let jobs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM background_jobs WHERE kind = 'collector'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(jobs, 1);
    assert!(!marker.exists(), "nothing the repository names ran");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&private);
    let _ = std::fs::remove_dir_all(&upstream);
}
