//! `GET` and `PUT /api/me/workspaces/{id}/project`: the instructions and
//! repositories the owner sets for a workspace, and the default repository of
//! its new threads and Companion sessions, against a throwaway Postgres.
//! Needs Docker; the container is removed on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::{hash_api_token, session_cache_key};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const HOME: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const PROJECT: &str = "aaaaaaaa-0000-4000-8000-0000000000aa";
const BOBS: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const THREADS: &str = "/api/companion/threads";

struct World {
    pg: common::Pg,
    pool: PgPool,
    app: Router,
    _root: tempfile::TempDir,
    /// Allowed by `workspace.additionalPaths`; `api` and `web` are in it.
    allowed: tempfile::TempDir,
    outside: tempfile::TempDir,
}

impl World {
    async fn new() -> Self {
        let (pg, _url, pool) = common::start_pg().await;
        let (root, allowed, outside) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        for repo in ["api", "web"] {
            std::fs::create_dir(allowed.path().join(repo)).unwrap();
        }
        exec(
            &pool,
            &format!(
                "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', true), ('{BOB}', 'bob', false);
                 INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
                   ('{HOME}', '{ALICE}', 'default', 'Default', 'a', true, 'personal'),
                   ('{PROJECT}', '{ALICE}', 'project', 'Project', 'p', false, 'personal'),
                   ('{BOBS}', '{BOB}', 'default', 'Default', 'b', true, 'personal');
                 INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
                 INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');
                 INSERT INTO settings (key, value, value_type, category) VALUES
                   ('workspace.rootPath', '{}', 'string', 'test'),
                   ('workspace.additionalPaths', '[\"{}\"]', 'json', 'test');",
                root.path().display(),
                allowed.path().canonicalize().unwrap().display(),
            ),
        )
        .await;
        for (token, user) in [("alice", ALICE), ("bob", BOB)] {
            let now = chrono::Utc::now();
            let iso = |d: chrono::DateTime<chrono::Utc>| {
                d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            };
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
        let app = app(&pool);
        Self {
            pg,
            pool,
            app,
            _root: root,
            allowed,
            outside,
        }
    }

    fn repo(&self, name: &str) -> PathBuf {
        self.allowed.path().canonicalize().unwrap().join(name)
    }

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
            .header("x-octipus-workspace", workspace)
            .header("content-type", "application/json");
        if !who.is_empty() {
            req = req.header("authorization", format!("Bearer {who}"));
        }
        let mut req = req
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&body)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned())),
        )
    }

    async fn get(&self, ws: &str) -> Value {
        let (status, body) = self.send("GET", &uri(ws), "alice", HOME, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn put(&self, ws: &str, body: Value) -> (StatusCode, Value) {
        self.send("PUT", &uri(ws), "alice", HOME, Some(body)).await
    }

    /// Saves `repos` as the next revision.
    async fn repos(&self, ws: &str, repos: Value) -> Value {
        let revision = self.get(ws).await["revision"].clone();
        let (status, body) = self
            .put(ws, json!({"expectedRevision": revision, "repos": repos}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// A light thread of [`PROJECT`]; `path` adds the field `projectPath`.
    async fn thread(&self, n: u32, path: Option<Value>) -> (StatusCode, Value) {
        let mut body = json!({"requestKey": key(n), "title": "Fix", "request": "Fix the login"});
        if let Some(path) = path {
            body["projectPath"] = path;
        }
        self.send("POST", THREADS, "alice", PROJECT, Some(body))
            .await
    }

    /// The project folder of the session that `made` names.
    async fn folder(&self, made: &(StatusCode, Value)) -> Option<PathBuf> {
        assert_eq!(made.0, StatusCode::OK, "{}", made.1);
        let path: Option<String> =
            sqlx::query_scalar("SELECT context->>'projectPath' FROM sessions WHERE id::text = $1")
                .bind(made.1["sessionId"].as_str().unwrap())
                .fetch_one(&self.pool)
                .await
                .unwrap();
        path.map(PathBuf::from)
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn end(self) {
        self.pool.close().await;
        drop(self.pg);
    }
}

/// The server with the settings as stored now.
fn app(pool: &PgPool) -> axum::Router {
    let state = AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        Env::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    ));
    router(Arc::new(state))
}

fn uri(ws: &str) -> String {
    format!("/api/me/workspaces/{ws}/project")
}

fn key(n: u32) -> String {
    format!("dddddddd-dddd-4ddd-8ddd-{n:012}")
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_saves_instructions_and_repositories() {
    let w = World::new().await;
    assert_eq!(
        w.get(PROJECT).await,
        json!({"workspaceId": PROJECT, "instructions": "", "revision": 0, "updatedAt": null, "repos": [], "models": []})
    );
    let (status, saved) = w
        .put(
            PROJECT,
            json!({"expectedRevision": 0, "instructions": "Answer in Dutch.\n", "repos": [
                {"rootPath": w.repo("web"), "baseBranch": "release/1.0"},
                {"rootPath": w.repo("web/../api"), "isDefault": true, "baseBranch": null},
            ]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert!(saved["updatedAt"].as_str().unwrap().ends_with('Z'));
    // In the owner's order, the new path resolved.
    assert_eq!(
        saved["repos"],
        json!([
            {"rootPath": w.repo("web"), "name": "web", "baseBranch": "release/1.0", "isDefault": false,
             "available": true, "reason": null},
            {"rootPath": w.repo("api"), "name": "api", "baseBranch": null, "isDefault": true,
             "available": true, "reason": null},
        ])
    );
    assert_eq!(
        (&saved["revision"], &saved["instructions"]),
        (&json!(1), &json!("Answer in Dutch.\n"))
    );
    assert_eq!(w.get(PROJECT).await, saved);

    // Only the given part is replaced.
    let (_, text) = w
        .put(
            PROJECT,
            json!({"expectedRevision": 1, "instructions": "Short."}),
        )
        .await;
    assert_eq!(
        (&text["revision"], &text["instructions"], &text["repos"]),
        (&json!(2), &json!("Short."), &saved["repos"])
    );
    let none = w.repos(PROJECT, json!([])).await;
    assert_eq!(
        (&none["revision"], &none["instructions"], &none["repos"]),
        (&json!(3), &json!("Short."), &json!([]))
    );

    // The revision before, one that never was, and two tabs at once.
    for stale in [0, 2, 9] {
        let (status, body) = w
            .put(
                PROJECT,
                json!({"expectedRevision": stale, "instructions": "Old"}),
            )
            .await;
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::CONFLICT, &json!("revision_conflict"))
        );
        assert!(body["error"].as_str().unwrap().ends_with('.'), "{body}");
    }
    let (status, _) = w
        .put(HOME, json!({"expectedRevision": 1, "instructions": "x"}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "never saved is revision 0");
    for (ws, revision) in [(HOME, 0), (PROJECT, 3)] {
        let same = (0..5).map(|n| {
            w.put(
                ws,
                json!({"expectedRevision": revision, "instructions": format!("tab {n}")}),
            )
        });
        let answers = futures_util::future::join_all(same).await;
        let won = answers.iter().filter(|a| a.0 == StatusCode::OK).count();
        let lost = answers
            .iter()
            .filter(|a| a.0 == StatusCode::CONFLICT)
            .count();
        assert_eq!((won, lost), (1, 4), "{answers:?}");
    }
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_cannot_be_saved_is_refused_and_changes_nothing() {
    let w = World::new().await;
    let link = w.repo("link");
    std::os::unix::fs::symlink(w.outside.path(), &link).unwrap();
    std::os::unix::fs::symlink(w.repo("api"), w.repo("same")).unwrap();
    std::fs::write(w.repo("file.txt"), "x").unwrap();
    let repo = |path: &Path| json!({"rootPath": path});
    let api = w.repo("api");
    let many: Vec<Value> = (0..51).map(|_| repo(&api)).collect();
    let refused = [
        (
            json!({"instructions": "€".repeat(16_001)}),
            "instructions_too_long",
        ),
        (json!({"repos": many}), "too_many_repos"),
        (
            json!({"repos": [{"rootPath": api, "isDefault": true}, {"rootPath": w.repo("web"), "isDefault": true}]}),
            "several_defaults",
        ),
        (json!({"repos": [repo(&api), repo(&api)]}), "duplicate_repo"),
        (
            json!({"repos": [repo(&api), repo(&w.repo("same"))]}),
            "duplicate_repo",
        ),
        (
            json!({"repos": [repo(&w.repo("gone"))]}),
            "folder_unavailable",
        ),
        (
            json!({"repos": [repo(&w.repo("file.txt"))]}),
            "folder_unavailable",
        ),
        (json!({"repos": [repo(&link)]}), "folder_unavailable"),
        (
            json!({"repos": [repo(w.outside.path())]}),
            "folder_unavailable",
        ),
        (
            json!({"repos": [{"rootPath": api, "baseBranch": "--upload-pack=x"}]}),
            "invalid_branch",
        ),
        (
            json!({"repos": [{"rootPath": api, "baseBranch": "a..b"}]}),
            "invalid_branch",
        ),
        (
            json!({"repos": [{"rootPath": api, "baseBranch": ""}]}),
            "invalid_branch",
        ),
    ];
    for (mut body, code) in refused {
        body["expectedRevision"] = json!(0);
        // A good part beside the refused one is not saved either.
        if body.get("instructions").is_none() {
            body["instructions"] = json!("kept?");
        }
        let (status, answer) = w.put(PROJECT, body).await;
        assert_eq!(
            (status, &answer["code"]),
            (StatusCode::BAD_REQUEST, &json!(code)),
            "{answer}"
        );
        assert!(!answer["error"].as_str().unwrap().is_empty());
    }
    for body in [
        json!({"instructions": "x"}),
        json!({"expectedRevision": -1}),
        json!({"expectedRevision": 0, "instructions": 5}),
        json!({"expectedRevision": 0, "repos": {}}),
        json!({"expectedRevision": 0, "repos": [{"baseBranch": "main"}]}),
        json!({"expectedRevision": 0, "repos": [{"rootPath": api, "isDefault": "yes"}]}),
    ] {
        let (status, answer) = w.put(PROJECT, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    }
    assert_eq!(w.get(PROJECT).await["revision"], 0);
    let (status, body) = w
        .put(
            PROJECT,
            json!({"expectedRevision": 0, "instructions": "€".repeat(16_000)}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.end().await;
}

/// A stored folder that is gone, or not allowed any more, is reported and may
/// stay; the other one can still be changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_that_went_away_stays_in_the_list() {
    let w = World::new().await;
    let (api, web) = (w.repo("api"), w.repo("web"));
    w.repos(
        PROJECT,
        json!([{"rootPath": api, "isDefault": true}, {"rootPath": web}]),
    )
    .await;
    std::fs::remove_dir(&api).unwrap();
    std::fs::remove_dir(&web).unwrap();
    std::os::unix::fs::symlink(w.outside.path(), &web).unwrap();
    let read = w.get(PROJECT).await;
    for repo in read["repos"].as_array().unwrap() {
        assert_eq!(repo["available"], false, "{repo}");
        assert!(!repo["reason"].as_str().unwrap().is_empty(), "{repo}");
    }
    let kept = w
        .repos(
            PROJECT,
            json!([{"rootPath": api}, {"rootPath": web, "baseBranch": "main"}]),
        )
        .await;
    assert_eq!(kept["repos"][0]["isDefault"], false);
    assert_eq!(kept["repos"][1]["baseBranch"], "main");
    // Another workspace never had it.
    let (status, body) = w
        .put(
            HOME,
            json!({"expectedRevision": 0, "repos": [{"rootPath": api}]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_owner_of_a_personal_workspace_reaches_it() {
    let w = World::new().await;
    let options = |ws: &str| format!("/api/me/workspaces/{ws}/model-options");
    let save = || Some(json!({"expectedRevision": 0, "instructions": "Mine"}));
    for (who, ws) in [
        ("bob", PROJECT),
        ("alice", BOBS),
        ("alice", SPACE),
        ("alice", "nonsense"),
        ("alice", "aaaaaaaa-0000-4000-8000-00000000dead"),
    ] {
        for (method, body) in [("GET", None), ("PUT", save())] {
            let (status, body) = w.send(method, &uri(ws), who, "", body).await;
            assert_eq!(
                (status, &body["error"]),
                (StatusCode::NOT_FOUND, &json!("Workspace not found")),
                "{who} {method} {ws}"
            );
        }
        let (status, _) = w.send("GET", &options(ws), who, "", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{who} {ws}");
    }
    for (method, body) in [("GET", None), ("PUT", save())] {
        let (status, _) = w.send(method, &uri(PROJECT), "", "", body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _) = w.send("GET", &options(PROJECT), "", "", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(w.count("workspace_projects").await, 0);
    w.end().await;
}

/// One repository works in two workspaces; deleting one, or giving it to
/// somebody else, takes only its own settings away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_belongs_to_as_many_workspaces_as_name_it() {
    let w = World::new().await;
    let api = w.repo("api");
    for (ws, text) in [(HOME, "Home"), (PROJECT, "Project")] {
        let (status, body) = w
            .put(ws, json!({"expectedRevision": 0, "instructions": text, "repos": [{"rootPath": api, "isDefault": true}]}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    exec(
        &w.pool,
        &format!(
            "INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) VALUES
               ('{HOME}', 'topic', 'build', 'primary', 'big'), ('{PROJECT}', 'topic', 'build', 'primary', 'big');"
        ),
    )
    .await;
    assert_eq!(w.folder(&w.thread(1, None).await).await, Some(api.clone()));
    let one = format!("/api/me/workspaces/{PROJECT}");
    let (_, shown) = w
        .send("GET", &format!("{one}/deletion"), "alice", HOME, None)
        .await;
    let agreed = json!({"digest": shown["digest"], "name": shown["name"]});
    let (status, body) = w.send("DELETE", &one, "alice", HOME, Some(agreed)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let mut state = body;
    for _ in 0..600 {
        if state["state"] == "done" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        state = w
            .send("GET", &format!("{one}/deletion"), "alice", HOME, None)
            .await
            .1;
    }
    assert_eq!(state["state"], "done", "{state}");
    assert_eq!(w.count("workspace_projects").await, 1);
    assert_eq!(w.count("workspace_project_repos").await, 1);
    assert_eq!(w.count("workspace_models").await, 1);
    let home = w.get(HOME).await;
    assert_eq!(
        (&home["instructions"], &home["repos"][0]["available"]),
        (&json!("Home"), &json!(true))
    );

    exec(
        &w.pool,
        &format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{HOME}', '{ALICE}', '{HOME}', 'webchat', 'h');
             INSERT INTO session_instructions (session_id, generation, instructions) VALUES ('{HOME}', '', 'Home');"
        ),
    )
    .await;
    let (status, body) = w
        .send(
            "POST",
            &format!("/api/me/workspaces/{HOME}/transfer"),
            "alice",
            "",
            Some(json!({"recipientUsername": "bob"})),
        )
        .await;
    assert!(status.is_success(), "{body}");
    let (status, bobs) = w.send("GET", &uri(HOME), "bob", "", None).await;
    assert_eq!(status, StatusCode::OK, "{bobs}");
    assert_eq!(
        (&bobs["instructions"], &bobs["repos"], &bobs["revision"]),
        (&json!(""), &json!([]), &json!(0))
    );
    assert_eq!(bobs["models"], json!([]));
    assert_eq!(w.count("workspace_models").await, 0);
    assert_eq!(w.count("session_instructions").await, 0);
    w.end().await;
}

/// Without `projectPath` a thread starts in the default repository, a path
/// and null win, and a request that is repeated is answered with its thread
/// whatever the default is by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thread_starts_in_the_default_repository() {
    let w = World::new().await;
    let (api, web) = (w.repo("api"), w.repo("web"));
    let before = w.thread(1, None).await;
    assert_eq!(w.folder(&before).await, None, "no default yet");
    w.repos(PROJECT, json!([{"rootPath": api}])).await;
    assert_eq!(
        w.folder(&w.thread(2, None).await).await,
        None,
        "none is the default"
    );

    let both = |first: bool| json!([{"rootPath": api, "isDefault": first}, {"rootPath": web, "isDefault": !first}]);
    w.repos(PROJECT, both(true)).await;
    let made = w.thread(3, None).await;
    assert_eq!(w.folder(&made).await, Some(api.clone()));
    let path = w.thread(4, Some(json!(web))).await;
    assert_eq!(w.folder(&path).await, Some(web.clone()));
    let without = w.thread(5, Some(Value::Null)).await;
    assert_eq!(w.folder(&without).await, None);
    let context: String =
        sqlx::query_scalar("SELECT context::text FROM sessions WHERE id::text = $1")
            .bind(made.1["sessionId"].as_str().unwrap())
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let context: Value = serde_json::from_str(&context).unwrap();
    assert_eq!(context["devMode"], true, "{context}");

    let goals = w.count("companion_goals").await;
    let again = async || {
        for (n, first) in [(1, &before), (3, &made)] {
            assert_eq!(&w.thread(n, None).await, first);
        }
        assert_eq!(&w.thread(4, Some(json!(web))).await, &path);
        assert_eq!(&w.thread(5, Some(Value::Null)).await, &without);
        // The same key with another choice is another request.
        for (n, other) in [
            (3, json!(web)),
            (3, Value::Null),
            (4, Value::Null),
            (5, json!(web)),
        ] {
            let (status, body) = w.thread(n, Some(other)).await;
            assert_eq!(
                (status, &body["code"]),
                (StatusCode::CONFLICT, &json!("conflict"))
            );
        }
        assert_eq!(w.thread(4, None).await.0, StatusCode::CONFLICT);
        assert_eq!(w.count("companion_goals").await, goals);
    };
    again().await;
    w.repos(PROJECT, both(false)).await;
    again().await;
    // Another workspace has its own default.
    let (_, other) = w
        .send(
            "POST",
            THREADS,
            "alice",
            HOME,
            Some(json!({"requestKey": key(9), "title": "x", "request": "y"})),
        )
        .await;
    assert_eq!(w.folder(&(StatusCode::OK, other)).await, None);

    // The default is away: a new thread says so and is not made without it.
    w.repos(PROJECT, both(true)).await;
    std::fs::remove_dir(&api).unwrap();
    let goals = w.count("companion_goals").await;
    let (status, body) = w.thread(6, None).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("scope_unavailable"))
    );
    let why = body["error"].as_str().unwrap();
    assert!(
        why.contains("default repository") && why.contains("api"),
        "{why}"
    );
    assert_eq!(w.count("companion_goals").await, goals);
    assert_eq!(w.thread(3, None).await, made);
    assert_eq!(
        w.folder(&w.thread(6, Some(json!(web))).await).await,
        Some(web)
    );
    w.end().await;
}

/// The same for a session of a supervised goal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_companion_session_starts_in_the_default_repository() {
    let w = World::new().await;
    let (api, web) = (w.repo("api"), w.repo("web"));
    exec(
        &w.pool,
        &format!("INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy) VALUES ('{ALICE}', '{PROJECT}', true, 'coordinate')"),
    )
    .await;
    w.repos(
        PROJECT,
        json!([{"rootPath": api, "isDefault": true}, {"rootPath": web}]),
    )
    .await;
    let (status, goal) = w
        .send(
            "POST",
            "/api/companion/goals",
            "alice",
            PROJECT,
            Some(json!({"requestKey": key(1), "title": "Tabs", "request": "Use tabs", "outcome": "Tabs",
                        "acceptanceCriteria": ["No spaces"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{goal}");
    let uri = format!(
        "/api/companion/goals/{}/sessions",
        goal["id"].as_str().unwrap()
    );
    let start = async |n: u32, path: Option<Value>| {
        let revision: i32 = sqlx::query_scalar("SELECT revision FROM companion_goals")
            .fetch_one(&w.pool)
            .await
            .unwrap();
        let mut body = json!({"requestKey": key(n), "expectedRevision": revision});
        if let Some(path) = path {
            body["projectPath"] = path;
        }
        w.send("POST", &uri, "alice", PROJECT, Some(body)).await
    };
    let made = start(2, None).await;
    assert_eq!(w.folder(&made).await, Some(api.clone()));
    w.repos(
        PROJECT,
        json!([{"rootPath": web, "isDefault": true}, {"rootPath": api}]),
    )
    .await;
    let again = start(2, None).await;
    assert_eq!(again.1["sessionId"], made.1["sessionId"], "{}", again.1);
    assert_eq!(start(2, Some(Value::Null)).await.0, StatusCode::CONFLICT);
    assert_eq!(w.folder(&start(3, Some(Value::Null)).await).await, None);
    std::fs::remove_dir(&web).unwrap();
    let (status, body) = start(4, None).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("scope_unavailable"))
    );
    assert_eq!(w.folder(&start(4, Some(json!(api))).await).await, Some(api));
    w.end().await;
}

/// The answer to a save was lost and the app sends it again: what it asks for
/// is stored, so it succeeds. Anything else is a conflict.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_save_that_is_stored_already_succeeds_again() {
    let w = World::new().await;
    std::os::unix::fs::symlink(w.repo("api"), w.repo("same")).unwrap();
    // Typed as a link, stored as the folder it leads to.
    let save = json!({"expectedRevision": 0, "instructions": "Answer in Dutch.", "repos": [
        {"rootPath": w.repo("same"), "baseBranch": "main", "isDefault": true}, {"rootPath": w.repo("web")},
    ]});
    let (status, saved) = w.put(PROJECT, save.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let again = w.put(PROJECT, save.clone()).await;
    assert_eq!(again, (StatusCode::OK, saved.clone()));
    let part = json!({"expectedRevision": 0, "instructions": "Answer in Dutch."});
    assert_eq!(w.put(PROJECT, part).await, (StatusCode::OK, saved.clone()));
    for (path, value) in [
        ("/instructions", json!("Answer in French.")),
        ("/repos/0/baseBranch", json!("dev")),
        ("/repos/0/isDefault", json!(false)),
        ("/repos/1/rootPath", json!(w.repo("gone"))),
        ("/repos", json!([])),
    ] {
        let mut other = save.clone();
        *other.pointer_mut(path).unwrap_or(&mut Value::Null) = value;
        let (status, body) = w.put(PROJECT, other).await;
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::CONFLICT, &json!("revision_conflict")),
            "{path}"
        );
    }
    // A new folder that cannot be checked now does not hide the conflict.
    // The disk answers neither yes nor no about such a name.
    let unread = |revision: u32| json!({"expectedRevision": revision, "repos": [{"rootPath": w.repo(&"x".repeat(300))}]});
    assert_eq!(w.put(PROJECT, unread(0)).await.0, StatusCode::CONFLICT);
    assert_eq!(
        w.put(PROJECT, unread(1)).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(w.get(PROJECT).await, saved);
    // The same request twice at once.
    let twice = json!({"expectedRevision": 1, "instructions": "Both"});
    let answers =
        futures_util::future::join_all((0..5).map(|_| w.put(PROJECT, twice.clone()))).await;
    for (status, body) in answers {
        assert_eq!((status, &body["revision"]), (StatusCode::OK, &json!(2)));
    }
    w.end().await;
}

/// Models of every kind: usable, off, no chat model, and one of Bob's.
async fn models(w: &World) {
    exec(
        &w.pool,
        &format!(
            r#"INSERT INTO model_config (name, provider, model_id, is_enabled, is_default, topic_roles, owner_user_id) VALUES
               ('house-build', 'openai', 'gpt-build', true, false, '{{"build": "primary"}}', NULL),
               ('house-spare', 'openai', 'gpt-spare', true, false, '{{"build": "backup"}}', NULL),
               ('big', 'openai', 'gpt-big', true, true, '{{}}', NULL),
               ('small', 'openai', 'gpt-small', true, false, '{{}}', NULL),
               ('off', 'openai', 'gpt-off', false, false, '{{}}', NULL),
               ('vectors', 'openai', 'text-embedding-3', true, false, '{{"embedding": "primary"}}', NULL),
               ('u/alice/mine', 'openai', 'gpt-alice', true, false, '{{}}', '{ALICE}'),
               ('u/bob/his', 'openai', 'gpt-bob', true, false, '{{}}', '{BOB}');
             INSERT INTO topics_config (topic, executor_model) VALUES ('build', 'small')
               ON CONFLICT (topic) DO UPDATE SET executor_model = 'small';
             INSERT INTO user_model_bindings (user_id, topic, model_name) VALUES ('{ALICE}', 'everyday', 'u/alice/mine');"#
        ),
    )
    .await;
}

fn topic(name: &str, slot: &str, model: &str) -> Value {
    json!({"scope": "topic", "name": name, "slot": slot, "modelName": model})
}

fn role(name: &str, model: &str) -> Value {
    json!({"scope": "role", "name": name, "slot": "primary", "modelName": model})
}

/// Where the workspace sets nothing the general settings apply, and only
/// models that can be used are offered.
#[tokio::test]
async fn the_choice_of_models_shows_what_applies_without_one() {
    let w = World::new().await;
    models(&w).await;
    let (status, options) = w
        .send(
            "GET",
            &format!("/api/me/workspaces/{PROJECT}/model-options"),
            "alice",
            HOME,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{options}");
    // What applies where the workspace sets nothing, her own binding included.
    assert_eq!(
        options["topics"][0],
        json!({"topic": "build", "label": "Build", "primary": "house-build", "backup": "house-spare", "executor": "small",
               "slots": ["primary", "backup", "executor"]})
    );
    assert_eq!(
        (
            &options["topics"][1]["topic"],
            &options["topics"][1]["primary"],
            &options["topics"][1]["backup"]
        ),
        (&json!("everyday"), &json!("u/alice/mine"), &Value::Null)
    );
    // Not bound: the default model.
    assert_eq!(options["topics"][3]["primary"], "big");
    // Background jobs have a primary only, and stay off without one.
    assert_eq!(
        options["topics"][4],
        json!({"topic": "background", "label": "Background", "primary": null, "backup": null, "executor": null,
               "slots": ["primary"]})
    );
    let names: Vec<&str> = options["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    for (name, offered) in [
        ("big", true),
        ("small", true),
        ("off", false),
        ("vectors", false),
        ("u/bob/his", false),
    ] {
        assert_eq!(names.contains(&name), offered, "{name}: {names:?}");
    }
    assert!(
        options["roles"]
            .as_array()
            .unwrap()
            .contains(&json!({"role": "coding", "topic": "build"})),
        "{options}"
    );
    w.end().await;
}

/// The models are a part of the project like the others: replaced as a whole
/// when sent, kept when not, and part of the revision.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_sets_models_for_topics_and_roles() {
    let w = World::new().await;
    models(&w).await;
    let list = json!([
        topic("build", "executor", "small"),
        topic("build", "primary", "big"),
        topic("background", "primary", "small"),
        role("coding", "small")
    ]);
    let (status, saved) = w
        .put(PROJECT, json!({"expectedRevision": 0, "models": list}))
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let shown = |mut m: Value| {
        m["available"] = json!(true);
        m["reason"] = Value::Null;
        m
    };
    assert_eq!(
        (&saved["revision"], &saved["models"]),
        (
            &json!(1),
            &json!([
                shown(role("coding", "small")),
                shown(topic("background", "primary", "small")),
                shown(topic("build", "executor", "small")),
                shown(topic("build", "primary", "big"))
            ])
        )
    );
    assert_eq!(w.get(PROJECT).await, saved);
    assert_eq!(w.get(HOME).await["models"], json!([]));
    // The answer was lost and it is sent again, in another order.
    let (status, again) = w
        .put(
            PROJECT,
            json!({"expectedRevision": 0, "models": [list[3], list[2], list[0], list[1]]}),
        )
        .await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    let (status, body) = w
        .put(PROJECT, json!({"expectedRevision": 0, "models": [list[0]]}))
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::CONFLICT, &json!("revision_conflict"))
    );
    let (_, text) = w
        .put(
            PROJECT,
            json!({"expectedRevision": 1, "instructions": "Short."}),
        )
        .await;
    assert_eq!(
        (&text["revision"], &text["models"]),
        (&json!(2), &saved["models"])
    );
    let (_, none) = w
        .put(PROJECT, json!({"expectedRevision": 2, "models": []}))
        .await;
    assert_eq!(
        (&none["models"], &none["instructions"]),
        (&json!([]), &json!("Short."))
    );
    w.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_model_the_owner_can_use_is_saved() {
    let w = World::new().await;
    models(&w).await;
    for (entry, code, why) in [
        (
            topic("build", "primary", "gone"),
            "model_unavailable",
            "The model 'gone' was removed or is not available to you.",
        ),
        (
            topic("build", "backup", "u/bob/his"),
            "model_unavailable",
            "The model 'u/bob/his' was removed or is not available to you.",
        ),
        (
            topic("build", "executor", "off"),
            "model_unavailable",
            "The model 'off' is turned off.",
        ),
        (
            role("coding", "vectors"),
            "model_unavailable",
            "The model 'vectors' cannot chat.",
        ),
        (
            role("nobody", "big"),
            "unknown_role",
            "The role 'nobody' does not exist.",
        ),
    ] {
        // Nothing beside it is saved either.
        let body = json!({"expectedRevision": 0, "instructions": "kept?", "models": [topic("verify", "primary", "big"), entry]});
        let (status, answer) = w.put(PROJECT, body).await;
        assert_eq!(
            (status, &answer["code"], &answer["error"]),
            (StatusCode::BAD_REQUEST, &json!(code), &json!(why))
        );
    }
    for bad in [
        json!({}),
        json!([5]),
        json!([topic("vision", "primary", "big")]),
        json!([topic("coding", "primary", "big")]),
        json!([topic("build", "spare", "big")]),
        // Neither has an effect on a background job.
        json!([topic("background", "backup", "big")]),
        json!([topic("background", "executor", "big")]),
        json!([topic("build", "primary", "")]),
        json!([{"scope": "role", "name": "coding", "slot": "backup", "modelName": "big"}]),
        json!([
            topic("build", "primary", "big"),
            topic("build", "primary", "small")
        ]),
    ] {
        let (status, answer) = w
            .put(PROJECT, json!({"expectedRevision": 0, "models": bad}))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {answer}");
    }
    assert_eq!(w.get(PROJECT).await["revision"], 0);

    // One that went away later stays in the list with the reason, and does
    // not stand in the way of another change.
    let set = [
        topic("build", "primary", "big"),
        topic("build", "backup", "small"),
    ];
    w.put(PROJECT, json!({"expectedRevision": 0, "models": set}))
        .await;
    exec(&w.pool, "UPDATE model_config SET is_enabled = false WHERE name = 'small'; DELETE FROM model_config WHERE name = 'big'").await;
    let read = w.get(PROJECT).await;
    assert_eq!(
        read["models"],
        json!([
            {"scope": "topic", "name": "build", "slot": "backup", "modelName": "small", "available": false, "reason": "The model 'small' is turned off."},
            {"scope": "topic", "name": "build", "slot": "primary", "modelName": "big", "available": false, "reason": "The model 'big' was removed or is not available to you."},
        ])
    );
    let next = json!({"expectedRevision": 1, "models": [set[0], set[1], topic("verify", "primary", "house-build")]});
    let (status, body) = w.put(PROJECT, next).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = w
        .put(
            PROJECT,
            json!({"expectedRevision": 2, "models": [topic("research", "primary", "small")]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    w.end().await;
}

/// The instructions steer every new conversation, so a token for chatting or
/// reading does not change them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_needs_the_write_scope_to_save() {
    let w = World::new().await;
    let mut revision = 0;
    for (n, (scopes, may)) in [
        ("api:chat,api:read", false),
        ("api:write", true),
        ("api:admin", true),
        ("", true),
    ]
    .into_iter()
    .enumerate()
    {
        let token = format!("octi_{n:040}");
        exec(
            &w.pool,
            &format!(
                "INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes)
                 VALUES ('{ALICE}', 't{n}', '{}', 'octi_{n}', '{{{scopes}}}')",
                hash_api_token(&token)
            ),
        )
        .await;
        let body = json!({"expectedRevision": revision, "instructions": format!("by {n}")});
        let (status, body) = w.send("PUT", &uri(PROJECT), &token, HOME, Some(body)).await;
        if may {
            assert_eq!(status, StatusCode::OK, "{scopes}: {body}");
            revision += 1;
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{scopes}: {body}");
            assert!(body["error"].as_str().unwrap().contains("api:write"));
        }
        assert_eq!(w.get(PROJECT).await["revision"], revision);
    }
    w.end().await;
}

/// With a default execution environment its folders decide for the list, a
/// thread, a goal's session and the default repository alike, though the
/// workspace paths say the opposite. A refusal stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one world, every way to start work
async fn new_work_follows_the_default_environment() {
    let mut w = World::new().await;
    let granted = w.outside.path().canonicalize().unwrap();
    let inside = granted.join("inside");
    std::fs::create_dir(&inside).unwrap();
    std::os::unix::fs::symlink(&inside, granted.join("same")).unwrap();
    let api = w.repo("api");
    // Saved before the environment was: it stays, and says that it cannot run.
    w.repos(PROJECT, json!([{"rootPath": api, "isDefault": true}]))
        .await;
    let old = w.thread(1, Some(json!(api))).await;
    assert_eq!(w.folder(&old).await, Some(api.clone()));
    let environments = json!([{
        "id": "e", "name": "e", "userId": ALICE, "workspaceId": null, "backend": "host",
        "hostIdentity": true, "roots": [granted], "enabled": true, "isDefault": true, "revision": 1,
    }]);
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', $1, 'json', 'test')")
        .bind(environments.to_string())
        .execute(&w.pool)
        .await
        .unwrap();
    w.app = app(&w.pool);
    let listed = w.get(PROJECT).await;
    assert_eq!(listed["repos"][0]["available"], false, "{listed}");
    let reason = listed["repos"][0]["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("approved folders"), "{reason}");
    exec(
        &w.pool,
        &format!("INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy) VALUES ('{ALICE}', '{PROJECT}', true, 'coordinate')"),
    )
    .await;
    let (status, goal) = w
        .send(
            "POST",
            "/api/companion/goals",
            "alice",
            PROJECT,
            Some(json!({"requestKey": key(2), "title": "Tabs", "request": "Use tabs", "outcome": "Tabs",
                        "acceptanceCriteria": ["No spaces"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{goal}");
    let id = goal["id"].as_str().unwrap();
    let session = async |n: u32, path: Option<Value>| {
        let revision: i32 =
            sqlx::query_scalar("SELECT revision FROM companion_goals WHERE id::text = $1")
                .bind(id)
                .fetch_one(&w.pool)
                .await
                .unwrap();
        let mut body = json!({"requestKey": key(n), "expectedRevision": revision});
        if let Some(path) = path {
            body["projectPath"] = path;
        }
        let uri = format!("/api/companion/goals/{id}/sessions");
        w.send("POST", &uri, "alice", PROJECT, Some(body)).await
    };

    let stored = async || (w.count("companion_goals").await, w.count("sessions").await);
    let before = stored().await;
    for path in [Some(json!(api)), None] {
        for (status, body) in [
            w.thread(3, path.clone()).await,
            session(3, path.clone()).await,
        ] {
            assert_eq!(
                (status, &body["code"]),
                (StatusCode::FORBIDDEN, &json!("scope_unavailable")),
                "{path:?} {body}"
            );
            let why = body["error"].as_str().unwrap();
            assert!(why.contains(&reason), "{why}");
            assert_eq!(why.contains("default repository"), path.is_none(), "{why}");
        }
    }
    assert_eq!(stored().await, before);
    // A request sent again is still answered with its thread.
    assert_eq!(w.thread(1, Some(json!(api))).await, old);

    let revision = listed["revision"].clone();
    let (status, body) = w
        .put(
            PROJECT,
            json!({"expectedRevision": revision, "repos": [{"rootPath": w.repo("web")}]}),
        )
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::BAD_REQUEST, &json!("folder_unavailable")),
        "{body}"
    );
    let saved = w
        .repos(
            PROJECT,
            json!([{"rootPath": api}, {"rootPath": granted.join("same"), "isDefault": true}]),
        )
        .await;
    assert_eq!(saved["repos"][1]["rootPath"], json!(inside));
    assert_eq!(saved["repos"][1]["available"], true, "{saved}");
    let mut n = 3;
    for path in [Some(json!(inside)), Some(json!(granted.join("same"))), None] {
        n += 1;
        let made = w.thread(n, path.clone()).await;
        assert_eq!(w.folder(&made).await, Some(inside.clone()), "{path:?}");
        assert_eq!(w.thread(n, path.clone()).await, made);
        let made = session(n, path.clone()).await;
        assert_eq!(w.folder(&made).await, Some(inside.clone()), "{path:?}");
    }
    w.end().await;
}
