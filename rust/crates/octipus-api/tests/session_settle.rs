//! A session settles when its linked pull request merges, and does what its
//! workspace asks for when it settles. GitHub is a server of the test's own
//! and `gh` a script, so nothing leaves the machine. Needs Docker; the
//! container is removed on drop.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::session_settle::{GitHub, sweep};
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

/// An administrator: her `gh` login is the server's.
const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const HOME: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const BOBS: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";

/// The pull requests the fake knows (path → status and body) and what it was
/// asked (path, `authorization`).
#[derive(Default)]
struct Fake {
    pulls: HashMap<String, (u16, Value)>,
    asked: Vec<(String, String)>,
}

struct World {
    _pg: common::Pg,
    pool: PgPool,
    state: Arc<AppState>,
    app: Router,
    fake: Arc<Mutex<Fake>>,
    origin: String,
    dir: tempfile::TempDir,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn pull(state: &str, merged: bool) -> Value {
    json!({ "state": state, "merged": merged, "title": "Add the thing",
            "merged_at": merged.then(|| chrono::Utc::now().to_rfc3339()),
            "head": { "sha": "0123456789012345678901234567890123456789" } })
}

/// The session of fixture `n`.
fn id(n: u32) -> String {
    format!("cccccccc-0000-4000-8000-{n:012}")
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn world() -> World {
    let (pg, _url, pool) = common::start_pg().await;
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', true), ('{BOB}', 'bob', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{HOME}', '{ALICE}', 'default', 'Default', 'a', true, 'personal'),
               ('{BOBS}', '{BOB}', 'default', 'Default', 'b', true, 'personal');
             INSERT INTO workspaces (id, slug, name, files_dir, kind, sponsor_user_id)
               VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared', '{ALICE}');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');"
        ),
    )
    .await;
    for (token, user) in [("alice", ALICE), ("bob", BOB)] {
        let iso = |d: chrono::DateTime<chrono::Utc>| {
            d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let now = chrono::Utc::now();
        let value = json!({
            "userId": user, "username": token, "isAdmin": token == "alice", "createdAt": iso(now),
            "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
        });
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(session_cache_key(token))
            .bind(value.to_string())
            .execute(&pool)
            .await
            .unwrap();
    }

    let fake = Arc::new(Mutex::new(Fake::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let routes = Router::new().fallback({
        let fake = Arc::clone(&fake);
        move |req: Request| async move {
            let auth = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let path = req.uri().path().to_owned();
            let mut fake = fake.lock().unwrap();
            fake.asked.push((path.clone(), auth));
            let (status, body) = fake
                .pulls
                .get(&path)
                .cloned()
                .unwrap_or((404, json!({ "message": "Not Found" })));
            (
                StatusCode::from_u16(status).unwrap(),
                [("content-type", "application/json")],
                body.to_string(),
            )
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

    // `gh api … repos/o/r/pulls/N` answers the file `N`, and every call is noted.
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    let at = dir.path().to_str().unwrap();
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{at}/gh.log'\nfor last; do :; done\n\
             cat \"{at}/${{last##*/}}\" 2>/dev/null || {{ echo 'gh: Not Found (HTTP 404)' >&2; exit 1; }}\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(
            pool.clone(),
            Env::from([(
                "MASTER_KEY".to_owned(),
                "test-only-master-key-0123456789abcdef".to_owned(),
            )]),
        ))
        .with_github(GitHub {
            api: origin.clone(),
            is_private_ip: |_| false,
            gh,
        });
    let state = Arc::new(state);
    World {
        _pg: pg,
        pool,
        app: router(Arc::clone(&state)),
        state,
        fake,
        origin,
        dir,
        server,
    }
}

impl World {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        who: &str,
        workspace: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {who}"))
            .header("x-octipus-workspace", workspace)
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn chat(&self, n: u32, user: &str, workspace: &str) -> String {
        exec(
            &self.pool,
            &format!(
                "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title)
                 VALUES ('{}', '{user}', '{workspace}', 'webchat', 'c{n}', 'Chat {n}')",
                id(n)
            ),
        )
        .await;
        id(n)
    }

    /// GitHub (the fake server and the fake `gh`) says this about `number`.
    fn says(&self, number: u32, state: &str, merged: bool) {
        self.answers(number, &pull(state, merged));
    }

    /// Merged, at `at`.
    fn says_merged_at(&self, number: u32, at: chrono::DateTime<chrono::Utc>) {
        let mut answer = pull("closed", true);
        answer["merged_at"] = json!(at.to_rfc3339());
        self.answers(number, &answer);
    }

    fn answers(&self, number: u32, answer: &Value) {
        std::fs::write(self.dir.path().join(number.to_string()), answer.to_string()).unwrap();
        self.fake
            .lock()
            .unwrap()
            .pulls
            .insert(format!("/repos/o/r/pulls/{number}"), (200, answer.clone()));
    }

    fn asked(&self) -> Vec<(String, String)> {
        self.fake.lock().unwrap().asked.clone()
    }

    fn gh_log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("gh.log")).unwrap_or_default()
    }

    async fn link(&self, session: &str, who: &str, workspace: &str, number: u32) -> Value {
        let (status, body) = self
            .send(
                "POST",
                &format!("/api/sessions/{session}/pull-requests"),
                who,
                workspace,
                Some(json!({ "url": format!("https://github.com/o/r/pull/{number}") })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let links = body["pullRequests"].as_array().unwrap();
        links
            .iter()
            .find(|l| l["number"] == number)
            .unwrap()
            .clone()
    }

    async fn settled(&self, session: &str) -> bool {
        sqlx::query_scalar("SELECT settled_at IS NOT NULL FROM sessions WHERE id::text = $1")
            .bind(session)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn outcome(&self, session: &str, number: i32) -> Option<String> {
        sqlx::query_scalar(
            "SELECT merge_outcome FROM session_pull_requests WHERE session_id::text = $1 AND number = $2",
        )
        .bind(session)
        .bind(number)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// A sweep `minutes` from now: what is due then is asked.
    async fn sweep_in(&self, minutes: i64) {
        sweep(
            &self.state,
            chrono::Utc::now() + chrono::Duration::minutes(minutes),
        )
        .await
        .unwrap();
    }

    /// A connection of `who`'s own to the fake GitHub, with `token`.
    async fn connect(&self, who: &str, workspace: &str, token: &str) {
        let (status, body) = self
            .send(
                "POST",
                "/api/vault",
                who,
                workspace,
                Some(json!({ "name": "GITHUB", "credentialType": "api_key", "value": token })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let connection = json!({ "id": "github", "origin": self.origin, "pathPrefix": "/",
            "auth": { "type": "bearer" }, "methods": ["GET"], "allowInsecureHttp": true });
        sqlx::query("UPDATE vault SET metadata = $2::jsonb WHERE id = $1::uuid")
            .bind(body["id"].as_str().unwrap())
            .bind(
                json!({ "apiConnection": connection, "apiConnectionNetwork": "operator" })
                    .to_string(),
            )
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// The settle log of `session`, once it has `rows` rows.
    async fn log(&self, session: &str, rows: usize) -> Vec<(String, String, String)> {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let log: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT action, outcome, detail FROM session_settle_log
                  WHERE session_id::text = $1 ORDER BY created_at",
            )
            .bind(session)
            .fetch_all(&self.pool)
            .await
            .unwrap();
            if log.len() >= rows {
                return log;
            }
            assert!(Instant::now() < end, "{session}: only {log:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn settle_by_hand(&self, session: &str, who: &str, workspace: &str) {
        let (status, body) = self
            .send(
                "PATCH",
                &format!("/api/sessions/{session}"),
                who,
                workspace,
                Some(json!({ "settled": true })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_settles_the_session_with_the_users_own_access() {
    let w = world().await;
    let session = w.chat(1, BOB, BOBS).await;
    w.says(7, "open", false);

    // Only a GitHub pull request's address.
    for url in ["https://example.com/o/r/pull/7", "o/r#7", ""] {
        let (status, _) = w
            .send(
                "POST",
                &format!("/api/sessions/{session}/pull-requests"),
                "bob",
                BOBS,
                Some(json!({ "url": url })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}");
    }

    // Bob has no GitHub access of his own, and the server's login is not his.
    let link = w.link(&session, "bob", BOBS, 7).await;
    let why = link["checkError"].as_str().unwrap();
    assert!(why.contains("under Secrets"), "{link}");
    assert_eq!(
        (link["state"].as_str(), link["source"].as_str()),
        (Some("open"), Some("user"))
    );
    assert!(link["checkedAt"].is_string(), "{link}");
    assert!(w.asked().is_empty(), "nothing was asked without access");
    assert_eq!(w.gh_log(), "", "the server's gh is for administrators");

    w.connect("bob", BOBS, "bobs-token").await;
    let link = w.link(&session, "bob", BOBS, 7).await;
    assert!(link["checkError"].is_null(), "{link}");
    assert_eq!(link["title"], "Add the thing", "{link}");
    assert_eq!(
        w.asked(),
        [(
            "/repos/o/r/pulls/7".to_owned(),
            "Bearer bobs-token".to_owned()
        )]
    );

    // Bounded: nothing is asked again before it is due.
    w.sweep_in(1).await;
    assert_eq!(w.asked().len(), 1);
    w.sweep_in(10).await;
    assert_eq!(w.asked().len(), 2);
    assert!(!w.settled(&session).await);

    exec(
        &w.pool,
        &format!(
            "UPDATE sessions SET snoozed_until = now() + interval '1 day' WHERE id = '{session}'"
        ),
    )
    .await;
    w.says(7, "closed", true);
    w.sweep_in(20).await;
    assert!(w.settled(&session).await);
    let snoozed: bool =
        sqlx::query_scalar("SELECT snoozed_until IS NOT NULL FROM sessions WHERE id::text = $1")
            .bind(&session)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(!snoozed, "settling ends a snooze");
    assert_eq!(w.outcome(&session, 7).await.as_deref(), Some("settled"));
    // A merged one is not asked about again.
    w.sweep_in(2000).await;
    assert_eq!(w.asked().len(), 3);

    // Moved back to active by hand, it stays there.
    let (status, body) = w
        .send(
            "PATCH",
            &format!("/api/sessions/{session}"),
            "bob",
            BOBS,
            Some(json!({ "settled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.sweep_in(4000).await;
    assert!(!w.settled(&session).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_or_working_session_and_an_open_sibling_are_not_settled() {
    let w = world().await;
    // Alice is an administrator: the server's `gh` answers for her.
    let kept = w.chat(1, ALICE, HOME).await;
    let working = w.chat(2, ALICE, HOME).await;
    let two = w.chat(3, ALICE, HOME).await;
    let earlier = w.chat(4, ALICE, HOME).await;
    for n in [1, 2, 3, 4] {
        w.says(n, "open", false);
    }
    w.says(5, "closed", true);
    for (session, n) in [(&kept, 1), (&working, 2), (&two, 3), (&two, 4)] {
        let link = w.link(session, "alice", HOME, n).await;
        assert!(link["checkError"].is_null(), "{link}");
    }
    assert!(
        w.gh_log()
            .contains("api --hostname github.com repos/o/r/pulls/1"),
        "{}",
        w.gh_log()
    );
    // Linked when it was merged already: kept as a note, nothing settles.
    let link = w.link(&earlier, "alice", HOME, 5).await;
    assert_eq!(
        (link["state"].as_str(), link["mergeOutcome"].as_str()),
        (Some("merged"), Some("earlier"))
    );

    exec(
        &w.pool,
        &format!("UPDATE sessions SET pinned = true WHERE id = '{kept}'"),
    )
    .await;
    exec(
        &w.pool,
        &format!(
            "INSERT INTO agents (id, session_id, user_id, status) VALUES ('a1', '{working}', '{ALICE}', 'running')"
        ),
    )
    .await;
    for n in [1, 2, 3] {
        w.says(n, "closed", true);
    }
    w.sweep_in(10).await;
    assert!(!w.settled(&kept).await, "a kept session is not settled");
    assert_eq!(w.outcome(&kept, 1).await.as_deref(), Some("kept"));
    assert!(!w.settled(&working).await, "a run is still going");
    assert!(!w.settled(&two).await, "its other pull request is open");
    assert!(!w.settled(&earlier).await);

    exec(&w.pool, "UPDATE agents SET status = 'completed'").await;
    w.says(4, "closed", false);
    w.sweep_in(20).await;
    assert!(w.settled(&working).await);
    // Closed without a merge does not hold back the merged one.
    assert!(w.settled(&two).await);
    assert!(!w.settled(&kept).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_that_cannot_be_read_says_why_and_settles_nothing() {
    let w = world().await;
    let session = w.chat(1, BOB, BOBS).await;
    w.connect("bob", BOBS, "t").await;
    let link = w.link(&session, "bob", BOBS, 9).await;
    assert!(
        link["checkError"].as_str().unwrap().contains("404"),
        "{link}"
    );

    for (status, part) in [(401, "refused"), (429, "rate limit"), (301, "moved")] {
        w.fake
            .lock()
            .unwrap()
            .pulls
            .insert("/repos/o/r/pulls/9".into(), (status, json!({})));
        let link = w.link(&session, "bob", BOBS, 9).await;
        assert!(
            link["checkError"].as_str().unwrap().contains(part),
            "{status}: {link}"
        );
    }
    assert!(!w.settled(&session).await);

    // It recovers, and Check now settles without waiting for the sweep.
    w.says(9, "closed", true);
    let link = w.link(&session, "bob", BOBS, 9).await;
    assert!(link["checkError"].is_null(), "{link}");
    assert!(w.settled(&session).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spaces_session_is_checked_with_the_spaces_connection_only() {
    let w = world().await;
    let session = w.chat(1, ALICE, SPACE).await;
    w.says(3, "open", false);
    // Not Alice's own login, although she is an administrator.
    let link = w.link(&session, "alice", SPACE, 3).await;
    assert!(
        link["checkError"]
            .as_str()
            .unwrap()
            .contains("no GitHub connection"),
        "{link}"
    );
    assert_eq!(w.gh_log(), "");

    let (status, body) = w
        .send(
            "PUT",
            &format!("/api/spaces/{SPACE}/github"),
            "alice",
            SPACE,
            Some(json!({ "token": "space-token" })),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    w.says(3, "closed", true);
    let link = w.link(&session, "alice", SPACE, 3).await;
    assert!(link["checkError"].is_null(), "{link}");
    assert_eq!(w.asked().last().unwrap().1, "Bearer space-token");
    assert!(w.settled(&session).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_reads_and_changes_a_sessions_pull_requests() {
    let w = world().await;
    let alices = w.chat(1, ALICE, HOME).await;
    w.says(1, "open", false);
    let link = w.link(&alices, "alice", HOME, 1).await;
    let link = link["id"].as_str().unwrap();
    let one = format!("/api/sessions/{alices}/pull-requests");
    for (method, uri, body) in [
        ("GET", one.clone(), None),
        (
            "POST",
            one.clone(),
            Some(json!({ "url": "https://github.com/o/r/pull/2" })),
        ),
        ("DELETE", format!("{one}/{link}"), None),
    ] {
        let (status, body) = w.send(method, &uri, "bob", BOBS, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}: {body}");
    }
    let (_, mine) = w
        .send("GET", "/api/sessions/pull-requests", "bob", BOBS, None)
        .await;
    assert_eq!(mine["pullRequests"], json!([]), "{mine}");
    let (_, mine) = w
        .send("GET", "/api/sessions/pull-requests", "alice", HOME, None)
        .await;
    assert_eq!(
        mine["pullRequests"][0]["sessionId"],
        alices.as_str(),
        "{mine}"
    );
    assert_eq!(
        mine["pullRequests"][0]["url"],
        "https://github.com/o/r/pull/1"
    );

    let (status, body) = w
        .send("DELETE", &format!("{one}/{link}"), "alice", HOME, None)
        .await;
    assert_eq!(
        (status, &body["pullRequests"]),
        (StatusCode::OK, &json!([])),
        "{body}"
    );
    let (status, _) = w
        .send("DELETE", &format!("{one}/{link}"), "alice", HOME, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Nor another's workspace choice.
    let actions = format!("/api/me/workspaces/{HOME}/settle-actions");
    let both = json!({ "cleanWorktrees": true, "stopProcesses": true });
    for (method, body) in [("GET", None), ("PUT", Some(both))] {
        let (status, _) = w.send(method, &actions, "bob", BOBS, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }
}

/// A process as `shell.run_background` keeps it: its own group, known to the
/// session until it has exited.
fn background(session: &str, command: &str) -> u32 {
    spawned(
        session,
        command,
        std::process::Command::new("sleep").arg("60"),
    )
}

fn spawned(session: &str, command: &str, program: &mut std::process::Command) -> u32 {
    let (key, entry) =
        octipus_tools::session_processes::starting(session, command.to_owned(), false);
    let mut child = program.process_group(0).spawn().unwrap();
    let pid = child.id();
    octipus_tools::session_processes::started(key, Some(pid));
    std::thread::spawn(move || {
        let _ = child.wait();
        drop(entry);
    });
    pid
}

fn alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
        || std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .is_ok_and(|o| o.status.success())
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The worktrees of one test, where the server makes them, removed at its end.
struct Trees(Vec<PathBuf>);

impl Drop for Trees {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn settle_actions_are_off_until_chosen_and_keep_what_would_be_lost() {
    let w = world().await;
    let off = w.chat(1, ALICE, HOME).await;
    let on = w.chat(2, ALICE, HOME).await;
    let idle = w.chat(3, ALICE, HOME).await;
    let actions = format!("/api/me/workspaces/{HOME}/settle-actions");
    let (_, chosen) = w.send("GET", &actions, "alice", HOME, None).await;
    assert_eq!(
        chosen,
        json!({ "cleanWorktrees": false, "stopProcesses": false })
    );

    // Nothing chosen: settling touches nothing.
    let spared = background(&off, "npm run dev");
    w.settle_by_hand(&off, "alice", HOME).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(alive(spared));
    assert!(w.log(&off, 0).await.is_empty());

    let both = json!({ "cleanWorktrees": true, "stopProcesses": true });
    let (status, chosen) = w
        .send("PUT", &actions, "alice", HOME, Some(both.clone()))
        .await;
    assert_eq!((status, chosen), (StatusCode::OK, both));

    // A clean worktree (nothing but what the project has) and one with work.
    let repo = w.dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let mut trees = Trees(Vec::new());
    for name in ["clean", "dirty"] {
        let tree = format!("settle-{}-{name}", std::process::id());
        let made = octipus_agent::swarm::create_worktree(&repo, &tree, None, false, None)
            .await
            .unwrap();
        octipus_agent::swarm::release_worktree(&tree);
        trees.0.push(made.path.clone());
        let result = json!({ "worktree": { "worktreePath": made.path } });
        sqlx::query(
            "INSERT INTO swarm_nodes (id, root_session_id, depth, kind, role, topic_path, model,
                    token_cap, wall_clock_cap_ms, fan_out_cap, brief_hash, status, result)
             VALUES ($1, $2::uuid, 1, 'subagent', 'coder', 'x', 'm', 1, 1, 0, 'h', 'completed', $3::jsonb)",
        )
        .bind(&tree)
        .bind(&on)
        .bind(result.to_string())
        .execute(&w.pool)
        .await
        .unwrap();
    }
    let (clean, dirty) = (trees.0[0].clone(), trees.0[1].clone());
    std::fs::write(dirty.join("work.txt"), "not committed\n").unwrap();

    let stopped = background(&on, "npm run dev");
    w.settle_by_hand(&on, "alice", HOME).await;
    let log = w.log(&on, 3).await;
    assert!(!alive(stopped), "{log:?}");
    assert!(alive(spared), "another session's command was stopped");
    assert!(!clean.exists(), "{log:?}");
    assert!(dirty.join("work.txt").exists(), "{log:?}");
    let has = |action: &str, outcome: &str, part: &str| {
        log.iter()
            .any(|(a, o, d)| a == action && o == outcome && d.contains(part))
    };
    assert!(has("stop_processes", "done", "npm run dev"), "{log:?}");
    assert!(has("clean_worktrees", "done", "clean"), "{log:?}");
    assert!(
        has("clean_worktrees", "skipped", "uncommitted changes"),
        "{log:?}"
    );
    let (_, read) = w
        .send(
            "GET",
            &format!("/api/sessions/{on}/pull-requests"),
            "alice",
            HOME,
            None,
        )
        .await;
    assert_eq!(read["settleLog"].as_array().unwrap().len(), 3, "{read}");

    // The week without activity settles too, and runs the same.
    let slept = background(&idle, "vite");
    exec(
        &w.pool,
        // The trigger would set the time back to now.
        &format!(
            "ALTER TABLE sessions DISABLE TRIGGER update_sessions_updated_at;
             UPDATE sessions SET updated_at = now() - interval '8 days' WHERE id = '{idle}';
             ALTER TABLE sessions ENABLE TRIGGER update_sessions_updated_at"
        ),
    )
    .await;
    octipus_api::cron::cleanup_sessions(&w.state, chrono::Utc::now())
        .await
        .unwrap();
    let log = w.log(&idle, 2).await;
    assert!(!alive(slept), "{log:?}");

    // What the test itself started.
    assert_eq!(octipus_tools::session_processes::stop(&off).len(), 1);
    assert!(!alive(spared));
}

/// Merged before the link was there: an old pull request a link points at, not
/// this chat's work finishing.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_merged_before_it_was_linked_settles_nothing() {
    let w = world().await;
    let ago = |minutes| chrono::Utc::now() - chrono::Duration::minutes(minutes);
    // The owner's link, whose first check fails.
    let by_hand = w.chat(1, ALICE, HOME).await;
    let link = w.link(&by_hand, "alice", HOME, 6).await;
    assert!(link["checkError"].is_string(), "{link}");
    // An agent's link to an old one, from a body or a listing it printed.
    let old = w.chat(2, ALICE, HOME).await;
    // Created and merged by one command: that is the chat's own.
    let own = w.chat(3, ALICE, HOME).await;
    for (session, number) in [(&old, 8), (&own, 9)] {
        let pr = octipus_tools::session_prs::PullRequest {
            repo: "o/r".into(),
            number,
        };
        octipus_tools::session_prs::record_opened(&w.pool, session, &pr)
            .await
            .unwrap();
    }
    w.says_merged_at(6, ago(2 * 24 * 60));
    w.says_merged_at(8, ago(2 * 24 * 60));
    w.says_merged_at(9, ago(1));
    w.sweep_in(70).await;
    assert!(!w.settled(&by_hand).await);
    assert_eq!(w.outcome(&by_hand, 6).await.as_deref(), Some("earlier"));
    assert!(!w.settled(&old).await);
    assert_eq!(w.outcome(&old, 8).await.as_deref(), Some("earlier"));
    assert!(w.settled(&own).await);
}

/// A merge the owner has come back after does not take the chat from under
/// them.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_before_the_owner_came_back_settles_nothing() {
    let w = world().await;
    let (status, body) = w
        .send(
            "PUT",
            &format!("/api/me/workspaces/{HOME}/settle-actions"),
            "alice",
            HOME,
            Some(json!({ "cleanWorktrees": false, "stopProcesses": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let wrote = w.chat(1, ALICE, HOME).await;
    let brought = w.chat(2, ALICE, HOME).await;
    let after = w.chat(3, ALICE, HOME).await;
    for (session, n) in [(&wrote, 1), (&brought, 2), (&after, 3)] {
        w.says(n, "open", false);
        w.link(session, "alice", HOME, n).await;
        w.settle_by_hand(session, "alice", HOME).await;
        w.log(session, 1).await;
    }
    let bring_back = async |session: &str| {
        let (status, body) = w
            .send(
                "PATCH",
                &format!("/api/sessions/{session}"),
                "alice",
                HOME,
                Some(json!({ "settled": false })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };

    w.says(1, "closed", true);
    w.says(2, "closed", true);
    // They write again, which ends settled, and start something.
    exec(
        &w.pool,
        &format!(
            "INSERT INTO messages (session_id, role, content) VALUES ('{wrote}', 'user', 'again');
             UPDATE sessions SET message_count = message_count + 1 WHERE id = '{wrote}'"
        ),
    )
    .await;
    assert!(!w.settled(&wrote).await);
    let started = background(&wrote, "npm run dev");
    // Or only move it back.
    bring_back(&brought).await;
    bring_back(&after).await;
    w.says(3, "closed", true);

    w.sweep_in(10).await;
    for (session, n) in [(&wrote, 1), (&brought, 2)] {
        assert!(!w.settled(session).await, "{n}");
        assert_eq!(w.outcome(session, n).await.as_deref(), Some("earlier"));
    }
    assert!(w.settled(&after).await, "it merged after they came back");
    assert!(alive(started), "what was just started was stopped");
    assert_eq!(octipus_tools::session_processes::stop(&wrote).len(), 1);
}

/// A chat that still needs its owner stays in view until it no longer does.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_still_needs_its_owner_is_not_settled() {
    let w = world().await;
    let mut chats = Vec::new();
    for n in 1..=6 {
        let session = w.chat(n, ALICE, HOME).await;
        w.says(n, "open", false);
        w.link(&session, "alice", HOME, n).await;
        chats.push(session);
    }
    let c = &chats;
    exec(
        &w.pool,
        &format!(
            "INSERT INTO pipelines (root_agent_id, session_id, user_id, title, type, status)
               VALUES ('r', '{}', '{ALICE}', 't', 'x', 'paused');
             INSERT INTO agents (id, session_id, user_id, status) VALUES ('f1', '{}', '{ALICE}', 'failed');
             UPDATE sessions SET metadata = '{{\"workPlan\":{{\"current\":{{\"steps\":[{{\"status\":\"blocked\"}}]}}}}}}'
               WHERE id = '{}';
             INSERT INTO permission_requests (user_id, agent_id, session_id, skill_id, action, context)
               VALUES ('{ALICE}', 'a', '{}', 'shell', 'run', '{{}}');
             INSERT INTO agent_approvals (id, user_id, session_id, agent_id, boot_id, summary, question)
               VALUES (gen_random_uuid(), '{ALICE}', '{}', 'a', 'b', 's', 'q');
             UPDATE sessions SET status = 'failed' WHERE id = '{}'",
            c[0], c[1], c[2], c[3], c[4], c[5]
        ),
    )
    .await;
    for n in 1..=6 {
        w.says(n, "closed", true);
    }
    w.sweep_in(10).await;
    for (n, session) in chats.iter().enumerate() {
        assert!(!w.settled(session).await, "chat {}", n + 1);
    }

    exec(
        &w.pool,
        &format!(
            "UPDATE pipelines SET status = 'completed';
             INSERT INTO agents (id, session_id, user_id, status) VALUES ('f2', '{}', '{ALICE}', 'completed');
             UPDATE sessions SET metadata = '{{}}' WHERE id = '{}';
             UPDATE permission_requests SET status = 'approved';
             UPDATE agent_approvals SET status = 'approved';
             UPDATE sessions SET status = 'active' WHERE id = '{}'",
            c[1], c[2], c[5]
        ),
    )
    .await;
    w.sweep_in(20).await;
    for (n, session) in chats.iter().enumerate() {
        assert!(w.settled(session).await, "chat {}", n + 1);
    }
}

/// Chats that have to wait do not fill the pass and leave a finished one out.
#[tokio::test(flavor = "multi_thread")]
async fn sessions_that_must_wait_do_not_crowd_out_a_finished_one() {
    let w = world().await;
    let finished = "ffffffff-ffff-4fff-8fff-ffffffffffff";
    exec(
        &w.pool,
        &format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
               SELECT ('cccccccc-0000-4000-8000-' || lpad(n::text, 12, '0'))::uuid, '{ALICE}', '{HOME}', 'webchat', 'w' || n
                 FROM generate_series(1, 300) n;
             INSERT INTO agents (id, session_id, user_id, status)
               SELECT 'a-' || id, id, '{ALICE}', 'running' FROM sessions;
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
               VALUES ('{finished}', '{ALICE}', '{HOME}', 'webchat', 'done');
             INSERT INTO session_pull_requests (session_id, repo, number, source, state, merged_at)
               SELECT id, 'o/r', 1, 'user', 'merged', now() FROM sessions"
        ),
    )
    .await;
    w.sweep_in(0).await;
    assert!(w.settled(finished).await);
}

/// Check now answers without waiting for the settle actions, so that a client
/// that goes away cannot cut them short.
#[tokio::test(flavor = "multi_thread")]
async fn check_now_does_not_wait_for_the_settle_actions() {
    let w = world().await;
    let session = w.chat(1, ALICE, HOME).await;
    let (status, body) = w
        .send(
            "PUT",
            &format!("/api/me/workspaces/{HOME}/settle-actions"),
            "alice",
            HOME,
            Some(json!({ "cleanWorktrees": false, "stopProcesses": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.says(1, "open", false);
    w.link(&session, "alice", HOME, 1).await;
    // It ignores the request to end, so stopping it takes a few seconds.
    let slow = spawned(
        &session,
        "server",
        std::process::Command::new("sh").args(["-c", "trap '' TERM; exec sleep 60"]),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    w.says(1, "closed", true);
    w.link(&session, "alice", HOME, 1).await;
    assert!(w.settled(&session).await);
    assert!(
        w.log(&session, 0).await.is_empty(),
        "the request waited for the actions"
    );
    w.log(&session, 1).await;
    assert!(!alive(slow));
}

/// Alice's connection answers for Alice's chats only.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_is_never_read_with_another_users_connection() {
    let w = world().await;
    w.connect("alice", HOME, "alices-token").await;
    let bobs = w.chat(1, BOB, BOBS).await;
    w.says(7, "closed", true);
    let link = w.link(&bobs, "bob", BOBS, 7).await;
    assert!(
        link["checkError"]
            .as_str()
            .unwrap()
            .contains("under Secrets"),
        "{link}"
    );
    w.sweep_in(70).await;
    assert!(w.asked().is_empty(), "{:?}", w.asked());
    assert!(!w.settled(&bobs).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_who_left_a_space_takes_no_token_along() {
    let w = world().await;
    let session = w.chat(1, ALICE, SPACE).await;
    let (status, body) = w
        .send(
            "PUT",
            &format!("/api/spaces/{SPACE}/github"),
            "alice",
            SPACE,
            Some(json!({ "token": "space-token" })),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    w.says(3, "open", false);
    w.link(&session, "alice", SPACE, 3).await;
    let before = w.asked().len();
    exec(
        &w.pool,
        &format!("DELETE FROM workspace_members WHERE user_id = '{ALICE}'"),
    )
    .await;
    w.says(3, "closed", true);
    w.sweep_in(10).await;
    let why: String = sqlx::query_scalar("SELECT check_error FROM session_pull_requests")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(why.contains("no longer a member"), "{why}");
    assert_eq!(w.asked().len(), before);
    assert!(!w.settled(&session).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_goals_session_and_a_running_pipeline_are_left_alone() {
    let w = world().await;
    let mut chats = Vec::new();
    for n in 1..=3 {
        let session = w.chat(n, ALICE, HOME).await;
        w.says(n, "open", false);
        w.link(&session, "alice", HOME, n).await;
        chats.push(session);
    }
    exec(
        &w.pool,
        &format!(
            "INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome, acceptance_criteria)
               VALUES ('{ALICE}', '{ALICE}', '{HOME}', gen_random_uuid(), 't', 'r', 'o', '[\"a\"]');
             INSERT INTO companion_session_links (goal_id, session_id, purpose)
               VALUES ('{ALICE}', '{}', 'work');
             INSERT INTO pipelines (root_agent_id, session_id, user_id, title, type, status) VALUES
               ('r', '{}', '{ALICE}', 't', 'x', 'running'),
               ('r', '{}', '{ALICE}', 't', 'x', 'awaiting_approval')",
            chats[0], chats[1], chats[2]
        ),
    )
    .await;
    for n in 1..=3 {
        w.says(n, "closed", true);
    }
    w.sweep_in(10).await;
    for (n, session) in chats.iter().enumerate() {
        assert!(!w.settled(session).await, "chat {}", n + 1);
    }
    exec(
        &w.pool,
        "UPDATE companion_goals SET state = 'completed'; UPDATE pipelines SET status = 'completed'",
    )
    .await;
    w.sweep_in(20).await;
    for (n, session) in chats.iter().enumerate() {
        assert!(w.settled(session).await, "chat {}", n + 1);
    }
}

/// Turns nobody typed (a monitor that waited for the merge, a private
/// check-in, a scheduled run) are not the owner coming back.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_owners_own_message_keeps_a_merge_from_settling() {
    let w = world().await;
    let rows = [
        r#"{"trigger":"monitor"}"#,
        r#"{"trigger":"monitor","visibility":"internal"}"#,
        r#"{"visibility":"internal"}"#,
        r#"{"automated":true}"#,
        r#"{"trigger":"user","automated":true}"#,
        r#"{"trigger":"user"}"#,
        // The owner's message in a group thread.
        r#"{"trigger":"room"}"#,
        // A guest's message the owner sent: the owner is at the chat.
        r#"{"trigger":"guest","guest":{"messageId":"g","name":"Dana"}}"#,
    ];
    let mut chats = Vec::new();
    for (n, _) in (1..).zip(rows) {
        let session = w.chat(n, ALICE, HOME).await;
        w.says(n, "open", false);
        w.link(&session, "alice", HOME, n).await;
        chats.push(session);
    }
    for (n, _) in (1..).zip(rows) {
        w.says(n, "closed", true);
    }
    for (session, metadata) in chats.iter().zip(rows) {
        exec(
            &w.pool,
            &format!(
                "INSERT INTO messages (session_id, role, content, metadata, created_at)
                 VALUES ('{session}', 'user', 'm', '{metadata}', clock_timestamp())"
            ),
        )
        .await;
    }
    w.sweep_in(10).await;
    for (session, metadata) in chats.iter().zip(rows) {
        let owners = metadata == r#"{"trigger":"user"}"#
            || metadata == r#"{"trigger":"room"}"#
            || metadata.starts_with(r#"{"trigger":"guest""#);
        assert_eq!(w.settled(session).await, !owners, "{metadata}");
    }
}

/// A pipeline that failed before a run that went well is not what the chat
/// waits for.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pipeline_holds_a_merge_only_until_a_later_run_succeeds() {
    let w = world().await;
    let mut chats = Vec::new();
    for n in 1..=3 {
        let session = w.chat(n, ALICE, HOME).await;
        w.says(n, "open", false);
        w.link(&session, "alice", HOME, n).await;
        chats.push(session);
    }
    // Failed, then a good run; a good run, then failed; failed with no run.
    for (session, failed_ago, ran_ago) in [
        (&chats[0], 60, Some(1)),
        (&chats[1], 1, Some(60)),
        (&chats[2], 60, None),
    ] {
        exec(
            &w.pool,
            &format!(
                "INSERT INTO pipelines (root_agent_id, session_id, user_id, title, type, status, created_at, completed_at)
                 VALUES ('r', '{session}', '{ALICE}', 't', 'x', 'failed',
                         now() - interval '2 hours', now() - interval '{failed_ago} minutes')"
            ),
        )
        .await;
        if let Some(ago) = ran_ago {
            exec(
                &w.pool,
                &format!(
                    "INSERT INTO agents (id, session_id, user_id, status, created_at)
                     VALUES ('a-{session}', '{session}', '{ALICE}', 'completed', now() - interval '{ago} minutes')"
                ),
            )
            .await;
        }
    }
    for n in 1..=3 {
        w.says(n, "closed", true);
    }
    w.sweep_in(10).await;
    assert!(w.settled(&chats[0]).await);
    assert!(!w.settled(&chats[1]).await, "it failed after the good run");
    assert!(!w.settled(&chats[2]).await);
}
