//! Crashes and failures (docs/plans/heavy-testing.md, step 3): the server is
//! killed in the middle of its work and started again. What was confirmed is
//! still there, nothing runs for ever or twice, and nothing is left behind.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;
use crate::fake_provider;
use crate::server;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fake_provider::FakeProvider;
use serde_json::{Value, json};
use server::Server;
use server::gateway::Socket;
use sqlx::PgPool;

const ADA: &str = "ada00000-0000-4000-8000-000000000001";
const HOME: &str = "ada00000-0000-4000-8000-0000000000aa";
const CHAT: &str = "ada00000-0000-4000-8000-0000000000c1";

/// One install, whose server may be killed and started again.
struct Install {
    pg: common::Pg,
    url: String,
    db: PgPool,
    work: tempfile::TempDir,
    model: FakeProvider,
    http: reqwest::Client,
}

impl Install {
    async fn new(rules: Value) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (pg, url, db) = common::start_pg_on(&port.to_string()).await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO users (id, username, email, is_admin, is_active, password_hash)
               VALUES ('{ADA}', 'ada', 'ada@example.com', true, true, 'x');
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
               VALUES ('{HOME}', '{ADA}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
               VALUES ('{CHAT}', '{ADA}', '{HOME}', 'webchat', 'webchat');"
        )))
        .execute(&db)
        .await
        .unwrap();
        server::sign_in(&db, "ada", ADA, true).await;
        Self {
            pg,
            url,
            db,
            work: tempfile::tempdir().unwrap(),
            model: FakeProvider::start(json!({"models": ["fake-model"], "rules": rules})).await,
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
        }
    }

    async fn start(&self) -> Server {
        self.start_with(&[]).await
    }

    async fn start_with(&self, more: &[(&str, &str)]) -> Server {
        let mut env = vec![
            ("OCTIPUS_SINGLE_PROCESS", "1"),
            ("BACKUP_ENABLED", "false"),
            ("BOOTSTRAP_PROVIDER", "ollama"),
            ("BOOTSTRAP_MODEL", "fake-model"),
            ("BOOTSTRAP_BASE_URL", self.model.url.as_str()),
        ];
        env.extend(more);
        Server::start(&self.url, self.work.path(), &env).await
    }

    async fn ask(&self, server: &Server, method: &str, path: &str, body: Value) -> (u16, Value) {
        let request = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", server.base))
            .header("authorization", "Bearer ada")
            .header("content-type", "application/json");
        let request = if method == "GET" {
            request
        } else {
            request.body(body.to_string())
        };
        let answer = request.send().await.unwrap();
        let status = answer.status().as_u16();
        let text = answer.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(json!(text)))
    }

    /// The chat as the web app shows it: who said what.
    async fn chat(&self, server: &Server) -> Vec<(String, String)> {
        let path = format!("/api/sessions/{CHAT}/messages");
        let (_, body) = self.ask(server, "GET", &path, Value::Null).await;
        body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| {
                let text = |k: &str| m[k].as_str().unwrap_or_default().to_owned();
                (text("role"), text("content"))
            })
            .collect()
    }

    async fn until_said(&self, server: &Server, what: &str) {
        until(what, async || {
            let chat = self.chat(server).await;
            chat.iter().any(|(_, text)| text.contains(what))
        })
        .await;
    }

    /// How often the model was asked what the rule number `rule` answers.
    fn asked(&self, rule: usize) -> usize {
        let report = self.model.report();
        let log = report["log"].as_array().unwrap();
        log.iter().filter(|r| r["rule"] == rule).count()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.db).await.unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.work.path().join("server.log")).unwrap()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{:#}\n{}", self.model.report(), self.log());
        }
    }
}

async fn until(what: &str, check: impl AsyncFn() -> bool) {
    let end = Instant::now() + Duration::from_secs(40);
    while !check().await {
        assert!(Instant::now() < end, "waited too long: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn say(socket: &mut Socket, text: &str) {
    socket
        .send(
            &json!({"type": "chat.send", "sessionId": CHAT, "workspaceId": HOME, "content": text, "mode": "queue"}),
        )
        .await;
}

const RUNNING: &str = "SELECT count(*) FROM agents WHERE status = 'running'";

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_goes_on_after_a_crash() {
    let install = Install::new(json!([
        {"match": {"lastUser": "Ring the bell"}, "reply": {"text": "The bell rang."}},
        {"match": {"lastUser": "Think for long"}, "reply": {"text": "Too late.", "delayMs": 120_000}},
        {"match": {"lastUser": "Wait in line"}, "reply": {"text": "Your turn came."}},
    ]))
    .await;
    let server = install.start().await;
    let mut socket = Socket::open(&server.base, "ada").await;
    say(&mut socket, "Ring the bell").await;
    install.until_said(&server, "The bell rang.").await;
    say(&mut socket, "Think for long").await;
    until("the model has the question", async || install.asked(1) > 0).await;
    say(&mut socket, "Wait in line").await;
    until("the message waits", async || {
        install
            .count("SELECT count(*) FROM session_followups WHERE status = 'pending'")
            .await
            == 1
    })
    .await;
    server.kill();

    let server = install.start().await;
    install.until_said(&server, "Your turn came.").await;
    let chat = install.chat(&server).await;
    let said: Vec<_> = chat.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(
        said,
        [
            "Ring the bell",
            "The bell rang.",
            "Think for long",
            "Octipus was restarted while I was working on this, so I did not finish it. Tell me to continue if you still need it.",
            "Wait in line",
            "Your turn came."
        ]
    );
    // The one under way is not asked again, and its user is told so.
    assert_eq!([0, 1, 2].map(|rule| install.asked(rule)), [1, 1, 1]);
    let told = "SELECT count(*) FROM session_followups
        WHERE status = 'interrupted' AND content = 'Think for long'";
    assert_eq!(install.count(told).await, 1);
    until("nothing runs", async || install.count(RUNNING).await == 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_ends_with_the_server() {
    let command = "echo once >> ran.txt; sleep 2931";
    let install = Install::new(json!([
        {"match": {"lastUser": "Run it", "afterTool": false},
         "reply": {"toolCalls": [{"name": "shell__run", "arguments": {"command": command, "useShell": true}}]}},
    ]))
    .await;
    let server = install.start().await;
    // The shell checks `execute` (`run` is the call's name): this lets the
    // chained command run without asking.
    let rule = json!({"toolId": "shell", "action": "execute", "level": "ALLOW"});
    let (status, body) = install
        .ask(&server, "PUT", "/api/tools/permissions", rule)
        .await;
    assert_eq!(status, 200, "{body}");
    let mut socket = Socket::open(&server.base, "ada").await;
    say(&mut socket, "Run it").await;
    until("the command runs", async || sleeping()).await;
    server.kill();

    let _server = install.start().await;
    until("the command is gone", async || !sleeping()).await;
    until("nothing runs", async || install.count(RUNNING).await == 0).await;
    assert_eq!(install.asked(0), 1);
}

/// Whether the command of the test above still runs.
fn sleeping() -> bool {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .any(|p| std::fs::read(p.path().join("cmdline")).is_ok_and(|c| c == b"sleep\x002931\x00"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_stops_halfway_or_never_answers() {
    let install = Install::new(json!([
        {"match": {"lastUser": "Half an answer"}, "times": 1, "reply": {"text": "One two three", "half": "cut"}},
        {"match": {"lastUser": "Half an answer"}, "reply": {"text": "One two three four"}},
        {"match": {"lastUser": "Then nothing"}, "reply": {"text": "One two three", "half": "silent"}},
        {"match": {"lastUser": "Ring the bell"}, "reply": {"text": "The bell rang."}},
    ]))
    .await;
    let server = install.start().await;
    let mut socket = Socket::open(&server.base, "ada").await;
    // Asked again, as after a connection that was refused or reset.
    say(&mut socket, "Half an answer").await;
    install.until_said(&server, "One two three four").await;
    // Stopped by its user, who can go on.
    say(&mut socket, "Then nothing").await;
    until("the model has the question", async || install.asked(2) > 0).await;
    let running = "SELECT id::text FROM agents WHERE status = 'running'";
    let agent: String = sqlx::query_scalar(running)
        .fetch_one(&install.db)
        .await
        .unwrap();
    socket
        .send(&json!({"type": "agent.stop", "agentId": agent}))
        .await;
    say(&mut socket, "Ring the bell").await;
    install.until_said(&server, "The bell rang.").await;
    until("nothing runs", async || install.count(RUNNING).await == 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_database_restarts() {
    let install = Install::new(json!([
        {"match": {"lastUser": "Ring the bell"}, "reply": {"text": "The bell rang."}},
        {"match": {"lastUser": "Slowly"}, "reply": {"text": "Slow but sure.", "delayMs": 6_000}},
    ]))
    .await;
    let server = install.start().await;
    let mut socket = Socket::open(&server.base, "ada").await;
    say(&mut socket, "Slowly").await;
    until("the model has the question", async || install.asked(1) > 0).await;
    common::docker(&["restart", "-t", "0", &install.pg.0]);
    install.until_said(&server, "Slow but sure.").await;
    say(&mut socket, "Ring the bell").await;
    install.until_said(&server, "The bell rang.").await;
    until("nothing runs", async || install.count(RUNNING).await == 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pipeline_waits_where_it_was_and_goes_on() {
    let install = Install::new(json!([
        {"match": {"lastUser": "Count the ships"}, "reply": {"text": "Three ships arrived."}},
        {"match": {"lastUser": "Publish this"}, "times": 1, "reply": {"text": "Too late.", "delayMs": 120_000}},
        {"match": {"lastUser": "Publish this"}, "reply": {"text": "Published."}},
    ]))
    .await;
    let server = install.start().await;
    let template = json!({"name": "Harbour report", "steps": [
        {"name": "Count", "topic": "general", "promptTemplate": "Count the ships for: {{description}}"},
        {"name": "Publish", "topic": "general", "promptTemplate": "Publish this: {{previousOutput}}"},
    ]});
    let (status, body) = install
        .ask(&server, "POST", "/api/pipelines/templates", template)
        .await;
    assert!(status == 200 && body["id"].is_string(), "{status} {body}");
    let run = json!({"templateName": "Harbour report", "description": "Monday", "sessionId": CHAT});
    let (status, body) = install.ask(&server, "POST", "/api/pipelines", run).await;
    assert!(status < 300, "{status} {body}");
    until("the second step runs", async || install.asked(1) > 0).await;
    let id: String = sqlx::query_scalar("SELECT id::text FROM pipelines")
        .fetch_one(&install.db)
        .await
        .unwrap();
    server.kill();

    let server = install.start().await;
    let path = format!("/api/pipelines/{id}");
    until("the run is paused", async || {
        install.ask(&server, "GET", &path, Value::Null).await.1["pipeline"]["status"] == "paused"
    })
    .await;
    assert_eq!(install.asked(2), 0, "went on by itself");
    let (status, body) = install
        .ask(&server, "POST", &format!("{path}/resume"), json!({}))
        .await;
    assert!(status < 300, "{status} {body}");
    // Repeating work after a crash is for the user to decide.
    let question = async || {
        let (_, run) = install.ask(&server, "GET", &path, Value::Null).await;
        run["pipeline"]["metadata"]["pendingApproval"]["requestId"].clone()
    };
    until("it asks first", async || question().await.is_string()).await;
    assert_eq!(install.asked(2), 0, "went on without an answer");
    let answer = json!({"type": "approval.respond", "requestId": question().await, "approved": true, "response": ""});
    let mut socket = Socket::open(&server.base, "ada").await;
    socket.send(&answer).await;
    until("the run is done", async || {
        install.ask(&server, "GET", &path, Value::Null).await.1["pipeline"]["status"] == "completed"
    })
    .await;
    assert_eq!([0, 1, 2].map(|rule| install.asked(rule)), [1, 1, 1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_document_is_kept() {
    let install = Install::new(json!([
        {"match": {"anyText": "harbour log"}, "reply": {"text": "Too late.", "delayMs": 120_000}},
    ]))
    .await;
    let server = install.start().await;
    let text = "The harbour log. ".repeat(400);
    let form = format!(
        "--XB\r\ncontent-disposition: form-data; name=\"files\"; filename=\"log.txt\"\r\n\
         content-type: text/plain\r\n\r\n{text}\r\n--XB--\r\n"
    );
    let answer = install
        .http
        .post(format!("{}/api/documents/upload", server.base))
        .header("authorization", "Bearer ada")
        .header("content-type", "multipart/form-data; boundary=XB")
        .body(form)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    until("the model reads it", async || install.asked(0) > 0).await;
    server.kill();

    let server = install.start().await;
    let list = async || {
        let (_, body) = install
            .ask(&server, "GET", "/api/documents", Value::Null)
            .await;
        body["documents"].clone()
    };
    until("the document is settled", async || {
        let status = &list().await[0]["status"];
        status == "failed" || status == "completed" || status == "processed"
    })
    .await;
    let documents = list().await;
    let raw = format!(
        "/api/documents/{}/raw",
        documents[0]["id"].as_str().unwrap()
    );
    assert_eq!(
        install.ask(&server, "GET", &raw, Value::Null).await,
        (200, json!(text))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn half_a_backup_does_not_count() {
    use std::os::unix::fs::PermissionsExt as _;
    let install = Install::new(json!([])).await;
    let tools = install.path("tools");
    std::fs::create_dir(&tools).unwrap();
    let dump = tools.join("pg_dump");
    // Writes for as long as the test runs, then fails.
    let script = "#!/bin/sh\nfor a; do case $a in --file=*) echo half > \"${a#--file=}\";; esac; done\n\
                  touch \"$HOME/dumping\"\nn=0\nwhile [ -d \"$HOME\" ] && [ $n -lt 600 ]; do sleep 0.1; n=$((n+1)); done\nexit 1\n";
    std::fs::write(&dump, script).unwrap();
    std::fs::set_permissions(&dump, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
    let server = install.start_with(&[("PATH", &path)]).await;
    let (status, body) = install
        .ask(&server, "POST", "/api/backups/run", json!({}))
        .await;
    assert_eq!(status, 202, "{body}");
    until("the backup is under way", async || {
        install.path("dumping").exists()
    })
    .await;
    server.kill();

    let server = install.start_with(&[("PATH", &path)]).await;
    let (_, body) = install
        .ask(&server, "GET", "/api/backups", Value::Null)
        .await;
    assert_eq!(
        (&body["running"], &body["backups"]),
        (&json!(false), &json!([])),
        "{body}"
    );
    let (status, body) = install
        .ask(&server, "POST", "/api/backups/run", json!({}))
        .await;
    assert_eq!(status, 202, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_start_is_cut_short() {
    let install = Install::new(json!([])).await;
    let url = format!("{}/fresh", install.url.rsplit_once('/').unwrap().0);
    let tables = async |db: &PgPool| -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname = 'fresh' AND state = 'active' AND query ILIKE 'CREATE TABLE%'")
            .fetch_one(db)
            .await
            .unwrap()
    };
    sqlx::raw_sql("CREATE DATABASE fresh")
        .execute(&install.db)
        .await
        .unwrap();
    let link = install.path("rust");
    std::os::unix::fs::symlink(common::repo().join("rust"), link).unwrap();
    let migrate = || Server::spawn("migrate", &url, install.work.path(), &[]);
    for wait in [0, 150, 400] {
        let server = migrate();
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end && tables(&install.db).await == 0 {}
        tokio::time::sleep(Duration::from_millis(wait)).await;
        server.kill();
    }
    let migrated = migrate().finish();
    assert!(migrated, "{}", install.log());
    let server = Server::start(&url, install.work.path(), &[]).await;
    let (status, _) = install
        .ask(&server, "GET", "/api/health", Value::Null)
        .await;
    assert_eq!(status, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn left_runs_are_paused_before_new_ones_start() {
    let install = Install::new(json!([])).await;
    install.start().await.kill();
    sqlx::query(
        "INSERT INTO pipelines (root_agent_id, session_id, user_id, workspace_id, title, type, status)
         VALUES ('root', $1::uuid, $2::uuid, $3::uuid, 'Left', 'Left', 'running')",
    )
    .bind(CHAT)
    .bind(ADA)
    .bind(HOME)
    .execute(&install.db)
    .await
    .unwrap();

    // While the left run cannot be paused, the server must not take new ones:
    // it would pause those too.
    let mut busy = install.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM pipelines FOR UPDATE")
        .execute(&mut *busy)
        .await
        .unwrap();
    let server = install.start().await;
    let answer = install.ask(&server, "GET", "/api/pipelines", Value::Null);
    tokio::pin!(answer);
    let early = tokio::time::timeout(Duration::from_secs(8), &mut answer).await;
    assert!(early.is_err(), "answers before it paused the left run");
    busy.commit().await.unwrap();
    assert_eq!(answer.await.0, 200);
    let paused = "SELECT count(*) FROM pipelines WHERE status = 'paused'";
    assert_eq!(install.count(paused).await, 1);
}
