//! Long runs with a lot of data (docs/plans/heavy-testing.md, step 4): twenty
//! people work on a filled database, and nothing the server uses may keep
//! growing. `LONG_RUN_MINUTES` says how long: an hour at night, a day by hand.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../crates/octipus-api/tests/common/mod.rs"]
mod common;
#[path = "../../../crates/octipus-models/tests/common/fake_provider.rs"]
mod fake_provider;
#[path = "long_run/seen.rs"]
mod seen;
#[path = "server/mod.rs"]
mod server;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fake_provider::FakeProvider;
use seen::{Sample, Seen};
use serde_json::{Value, json};
use server::Server;
use server::gateway::Socket;
use sqlx::{AssertSqlSafe, PgPool};

const PEOPLE: usize = 20;

/// Invented data: 100,000 messages in 500 chats, 10,000 notes, 2,000 documents
/// and 12,000 passages to search, and a schedule for everybody.
const FILL: &str = "
INSERT INTO users (id, username, email, is_admin, is_active, password_hash)
  SELECT md5('user' || n)::uuid, 'user' || n, 'user' || n || '@example.com', n = 0, true, 'x'
    FROM generate_series(0, 19) n;
INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
  SELECT id, 'default', 'Default', 'default', true, 'personal' FROM users;
CREATE FUNCTION words(seed int, size int) RETURNS text LANGUAGE sql IMMUTABLE AS $$
  SELECT string_agg((ARRAY['harbour','ship','anchor','storm','crane','cargo','pilot','tide','rope','buoy',
    'captain','engine','signal','lantern','deck','compass'])[1 + abs(hashint4(seed * 1000 + i)) % 16]
    || abs(hashint4(seed + i)) % 97, ' ') FROM generate_series(1, size) i $$;
INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, created_at, updated_at)
  SELECT md5('chat' || n)::uuid, u.id, w.id, 'webchat', 'webchat', words(n, 4),
         now() - n * interval '1 hour', now() - n * interval '1 hour'
    FROM generate_series(0, 499) n JOIN users u ON u.username = 'user' || n % 20 JOIN workspaces w ON w.user_id = u.id;
INSERT INTO messages (session_id, role, content, created_at)
  SELECT md5('chat' || n % 500)::uuid, (CASE WHEN n / 500 % 2 = 0 THEN 'user' ELSE 'assistant' END)::message_role,
         words(n, 30), now() - (100000 - n) * interval '10 seconds'
    FROM generate_series(0, 99999) n;
INSERT INTO notes (user_id, workspace_id, slug, title, body, body_sha256, tags)
  SELECT u.id, w.id, 'note-' || n, 'Note ' || n, b, encode(sha256(b::bytea), 'hex'), ARRAY['log']
    FROM generate_series(0, 9999) n JOIN users u ON u.username = 'user' || n % 20 JOIN workspaces w ON w.user_id = u.id
   CROSS JOIN LATERAL words(n, 120) b;
INSERT INTO documents (user_id, workspace_id, filename, original_name, mime_type, size, ocr_text, summary, status, storage_path)
  SELECT u.id::text, w.id, 'd' || n || '.txt', 'Log ' || n || '.txt', 'text/plain', 900, words(n, 100), words(n, 10),
         'completed', 'd' || n || '.txt'
    FROM generate_series(0, 1999) n JOIN users u ON u.username = 'user' || n % 20 JOIN workspaces w ON w.user_id = u.id;
INSERT INTO embeddings (source_id, user_id, workspace_id, purpose, content, model, content_sha256, embedding_version, embedding)
  SELECT 'filled:' || n, u.id, w.id, 'document', c, 'nomic-embed-text', md5(c), 'nomic-embed-text/64',
         (SELECT array_agg((hashint4(n * 64 + i) % 1000)::real) FROM generate_series(1, 64) i)::vector
    FROM generate_series(0, 11999) n JOIN users u ON u.username = 'user' || n % 20 JOIN workspaces w ON w.user_id = u.id
   CROSS JOIN LATERAL words(n, 60) c;
INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
  SELECT id, 'Watch', 'schedule', '{\"cronExpression\": \"*/10 * * * *\"}', 'spawn_agent',
         '{\"agentPrompt\": \"Ring the bell\"}', true, now() + interval '1 minute' FROM users;
DROP FUNCTION words;
ANALYZE;
";

/// What a person can wait for, on a busy small machine.
const PATIENCE: Duration = Duration::from_mins(1);

struct Harbour {
    db: PgPool,
    http: reqwest::Client,
    base: String,
    /// Every address that shows something without naming a thing, and whether
    /// only admins may see it.
    pages: Vec<(String, bool)>,
    seen: Seen,
    end: Instant,
}

/// Numbers that look random and are the same in every run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % n
    }
}

impl Harbour {
    async fn ask(&self, who: &str, method: &str, path: &str, body: Option<Value>) -> Value {
        let body = body.map(|b| ("application/json".to_owned(), b.to_string()));
        self.send(who, method, path, body).await
    }

    async fn send(
        &self,
        who: &str,
        method: &str,
        path: &str,
        body: Option<(String, String)>,
    ) -> Value {
        let mut request = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .bearer_auth(who)
            .timeout(PATIENCE);
        if let Some((kind, body)) = body {
            request = request.header("content-type", kind).body(body);
        }
        let start = Instant::now();
        let answer = async {
            let answer = request.send().await?;
            let status = answer.status().as_u16();
            Ok::<_, reqwest::Error>((status, answer.text().await?))
        }
        .await;
        let (status, text) = answer.unwrap_or_else(|e| (0, format!("{e:?}")));
        let shown = path.split('?').next().unwrap();
        self.seen
            .answer(&format!("{method} {shown}"), status, &text, start.elapsed());
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    /// A chat of its own, sometimes with a lost connection during the answer.
    async fn chat(&self, who: &str, dice: &mut Dice) {
        let new = json!({"channelType": "webchat", "title": "Harbour"});
        let made = self.ask(who, "POST", "/api/sessions", Some(new)).await;
        let id = made["session"]["id"].as_str().or(made["id"].as_str());
        let Some(id) = id.map(str::to_owned) else {
            self.seen.wrong(&format!("no new chat: {made}"));
            return;
        };
        let path = format!("/api/sessions/{id}/messages");
        for turn in 1..=1 + dice.below(3) {
            let mut socket = Socket::open(&self.base, who).await;
            let text = ["Ring the bell", "Tell a long story", "Greet the harbour"][dice.below(3)];
            socket
                .send(&json!({"type": "chat.send", "sessionId": id, "content": text, "mode": "queue"}))
                .await;
            let lost = dice.below(4) == 0;
            let listen = if lost { 50 } else { 1_500 };
            socket.hear(Duration::from_millis(listen)).await;
            // Closed without a goodbye, and the answer is still to come.
            let socket = (!lost).then_some(socket);
            let end = Instant::now() + PATIENCE;
            loop {
                let chat = self.ask(who, "GET", &path, None).await;
                let all = chat["messages"].as_array().into_iter().flatten();
                let answers = all.filter(|m| m["role"] == "assistant");
                let said: Vec<_> = answers.filter_map(|m| m["content"].as_str()).collect();
                let said: Vec<_> = said.into_iter().filter(|s| !s.is_empty()).collect();
                if said.len() >= turn {
                    if text.starts_with("Greet") && !said.concat().contains("said hello") {
                        self.seen
                            .wrong(&format!("the plugin did not answer: {said:?}"));
                    }
                    break;
                }
                if Instant::now() > end {
                    self.seen
                        .wrong(&format!("no answer to {text:?} after {said:?}"));
                    return;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            drop(socket);
        }
        let gone = format!("/api/sessions/{id}");
        self.ask(who, "DELETE", &gone, None).await;
    }

    async fn note(&self, who: &str, dice: &mut Dice) {
        let title = format!("Log {}", dice.below(1_000_000));
        let note =
            json!({"title": title, "body": "The tide came at noon. ".repeat(dice.below(200))});
        let made = self.ask(who, "POST", "/api/notes", Some(note)).await;
        let id = made["note"]["id"].as_str().or(made["id"].as_str());
        let Some(id) = id else {
            self.seen.wrong(&format!("no new note: {made}"));
            return;
        };
        let note = json!({"id": id, "title": title, "body": "The tide came at one."});
        self.ask(who, "POST", "/api/notes", Some(note)).await;
        let path = format!("/api/notes/{id}");
        self.ask(who, "GET", &path, None).await;
        self.ask(who, "DELETE", &path, None).await;
    }

    async fn todo(&self, who: &str) {
        let made = self
            .ask(
                who,
                "POST",
                "/api/tasks",
                Some(json!({"title": "Paint the buoy"})),
            )
            .await;
        let id = made["task"]["id"].as_str().or(made["id"].as_str());
        let Some(id) = id else {
            self.seen.wrong(&format!("no new to-do: {made}"));
            return;
        };
        let path = format!("/api/tasks/{id}");
        self.ask(who, "PATCH", &path, Some(json!({"status": "done"})))
            .await;
        self.ask(who, "DELETE", &path, None).await;
    }

    async fn document(&self, who: &str, dice: &mut Dice) {
        let text = format!("The harbour log {}. ", dice.below(1_000_000)).repeat(300);
        let form = format!(
            "--XB\r\ncontent-disposition: form-data; name=\"files\"; filename=\"log.txt\"\r\n\
             content-type: text/plain\r\n\r\n{text}\r\n--XB--\r\n"
        );
        let kind = "multipart/form-data; boundary=XB".to_owned();
        let made = self
            .send(who, "POST", "/api/documents/upload", Some((kind, form)))
            .await;
        let id = made["uploaded"][0]["id"].as_str();
        let Some(id) = id else {
            self.seen.wrong(&format!("no new document: {made}"));
            return;
        };
        let path = format!("/api/documents/{id}");
        let end = Instant::now() + PATIENCE;
        loop {
            let now = self.ask(who, "GET", &path, None).await;
            let status = now["document"]["status"]
                .as_str()
                .or(now["status"].as_str());
            if matches!(status, Some("completed" | "failed")) {
                if status == Some("failed") {
                    self.seen.wrong(&format!("a document failed: {now}"));
                }
                break;
            }
            if Instant::now() > end {
                self.seen.wrong("a document was not read in time");
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.ask(who, "DELETE", &path, None).await;
    }

    async fn search(&self, who: &str, dice: &mut Dice) {
        let word = ["harbour", "ship", "storm", "cargo", "lantern"][dice.below(5)];
        for path in ["/api/search", "/api/sessions/search"] {
            self.ask(who, "GET", &format!("{path}?q={word}"), None)
                .await;
        }
        let query = json!({"query": format!("the {word} at noon")});
        self.ask(who, "POST", "/api/knowledge/search", Some(query))
            .await;
        self.ask(who, "GET", &format!("/api/notes?q={word}"), None)
            .await;
    }

    async fn look_around(&self, who: &str, dice: &mut Dice) {
        for _ in 0..6 {
            let (path, admin) = &self.pages[dice.below(self.pages.len())];
            let who = if *admin { "user0" } else { who };
            self.ask(who, "GET", path, None).await;
        }
    }

    async fn person(&self, n: usize) {
        let who = format!("user{n}");
        let mut dice = Dice(n as u64 + 1);
        while Instant::now() < self.end {
            match dice.below(12) {
                0..=2 => self.chat(&who, &mut dice).await,
                3 => self.note(&who, &mut dice).await,
                4 => self.todo(&who).await,
                5 => self.document(&who, &mut dice).await,
                6 | 7 => self.search(&who, &mut dice).await,
                _ => self.look_around(&who, &mut dice).await,
            }
            let pause = 500 + dice.below(2_500) as u64;
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
    }

    async fn number(&self, sql: &'static str) -> usize {
        let n: i64 = sqlx::query_scalar(sql).fetch_one(&self.db).await.unwrap();
        usize::try_from(n).unwrap()
    }

    async fn sample(&self, server: &Server, work: &Path) -> Sample {
        let connections =
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()";
        let mut sample = seen::of_process(server.id());
        sample.push(("connections", self.number(connections).await));
        sample.push(("temporary files", seen::files(&work.join("tmp"))));
        sample.push(("files", seen::files(work)));
        sample
    }
}

/// What must be empty once everybody has gone home.
const QUEUES: &[(&str, &str)] = &[
    (
        "agents that run",
        "SELECT count(*) FROM agents WHERE status = 'running'",
    ),
    (
        "messages that wait",
        "SELECT count(*) FROM session_followups WHERE status = 'pending'",
    ),
    (
        "documents that wait",
        "SELECT count(*) FROM documents WHERE status NOT IN ('completed', 'failed')",
    ),
    (
        "open transactions",
        "SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%'
            AND state_change < now() - interval '30 seconds'",
    ),
];

/// These need the internet or a service that is not set up, and say so.
const NOT_ASKED: &[&str] = &[
    // An answer that never ends.
    "/api/logs/stream",
    // There is no such service, which the log calls an error.
    "/api/models/providers/litellm/models",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn pages() -> Vec<String> {
    let contract = root().join("contract/openapi.json");
    let contract: Value = serde_json::from_slice(&std::fs::read(contract).unwrap()).unwrap();
    let paths = contract["paths"].as_object().unwrap().iter();
    paths
        .filter(|(path, on)| on["get"].is_object() && !path.contains('{'))
        .filter(|(path, _)| !NOT_ASKED.contains(&path.as_str()))
        .map(|(path, _)| path.clone())
        .collect()
}

/// Switch all modules on, and find out which pages are for admins.
async fn prepare(harbour: &mut Harbour) {
    let all = harbour.ask("user0", "GET", "/api/modules", None).await;
    for module in all["modules"].as_array().unwrap() {
        if module["id"] == "protection" {
            continue; // It needs a model with tools that is known to be local.
        }
        let path = format!("/api/modules/{}", module["id"].as_str().unwrap());
        let on = Some(json!({"on": true}));
        let answer = harbour.ask("user0", "PUT", &path, on).await;
        assert!(answer["error"].is_null(), "{path}: {answer}");
    }
    for path in pages() {
        let answer = harbour.ask("user1", "GET", &path, None).await;
        let admin = answer["error"] == "Admin access required";
        harbour.pages.push((path, admin));
    }
    harbour.seen = Seen::default();
}

/// The plugin of the browser tests, built and installed as an admin does it.
async fn install_plugin(harbour: &Harbour, work: &Path) {
    let source = root().join("rust/crates/octipus-plugins/fixtures/greeter");
    let target = octipus_plugins::build::default_target_dir();
    let build = {
        let source = source.clone();
        tokio::task::spawn_blocking(move || {
            octipus_plugins::build::build(&source, "greeter", &target)
        })
    };
    let wasm = build.await.unwrap().unwrap_or_else(|e| panic!("{e}"));
    let folder: PathBuf = work.join("greeter");
    std::fs::create_dir(&folder).unwrap();
    std::fs::copy(wasm, folder.join("greeter.wasm")).unwrap();
    let manifest = "octipus-plugin.json";
    std::fs::copy(source.join(manifest), folder.join(manifest)).unwrap();
    let folder = json!({"path": folder});
    let shown = harbour
        .ask(
            "user0",
            "POST",
            "/api/plugin-packages/preview",
            Some(folder),
        )
        .await;
    let declared = shown["declarations"].as_array().unwrap().iter();
    let declared: Vec<_> = declared.map(|d| d["id"].clone()).collect();
    let agreed = json!({"previewId": shown["previewId"], "contentHash": shown["contentHash"],
        "accepted": declared, "enable": true});
    let installed = harbour
        .ask(
            "user0",
            "POST",
            "/api/plugin-packages/install",
            Some(agreed),
        )
        .await;
    assert!(installed["error"].is_null(), "{installed}\n{shown}");
    let end = Instant::now() + PATIENCE;
    loop {
        let all = harbour
            .ask("user0", "GET", "/api/plugin-packages", None)
            .await;
        if all.to_string().contains("\"connected\":true") {
            break;
        }
        assert!(Instant::now() < end, "the plugin does not start: {all}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes an hour: LONG_RUN_MINUTES, see docs/TESTING.md"]
async fn nothing_keeps_growing() {
    let minutes = std::env::var("LONG_RUN_MINUTES").map_or(60, |m| m.parse().unwrap());
    let time = Duration::from_mins(minutes);
    let (_pg, url, db) = common::start_pg().await;
    sqlx::raw_sql(FILL).execute(&db).await.unwrap();
    let rules = json!([
        {"match": {"lastUser": "long story"}, "reply": {"text": "Once upon a tide. ".repeat(200), "delayMs": 300}},
        {"match": {"lastUser": "Greet the harbour", "tool": "mcp__plugin_greeter__hello", "afterTool": false},
         "reply": {"toolCalls": [{"name": "mcp__plugin_greeter__hello", "arguments": {"name": "Ada"}}]}},
        {"match": {"afterTool": true, "anyText": "Hello, Ada"}, "reply": {"text": "The plugin said hello."}},
        {"match": {"lastUser": "Greet the harbour"}, "reply": {"text": "There is no plugin."}},
        {"match": {"anyText": ""}, "reply": {"text": "The bell rang."}},
    ]);
    let script = json!({"models": ["fake-model"], "rules": rules, "embedding": {"dimension": 64}});
    let model = FakeProvider::start(script).await;
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir(work.path().join("tmp")).unwrap();
    let temporary = work.path().join("tmp").to_string_lossy().into_owned();
    let server = Server::start(
        &url,
        work.path(),
        &[
            ("OCTIPUS_SINGLE_PROCESS", "1"),
            ("BACKUP_ENABLED", "false"),
            // The default of 10 refuses a message now and then.
            ("MAX_CONCURRENT_AGENTS", "100"),
            ("BOOTSTRAP_PROVIDER", "ollama"),
            ("BOOTSTRAP_MODEL", "fake-model"),
            ("BOOTSTRAP_BASE_URL", model.url.as_str()),
            ("TMPDIR", temporary.as_str()),
        ],
    )
    .await;
    // The first answer comes after the start, which adds the default model only
    // when there is none yet.
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("{}/health", server.base))
        .send()
        .await
        .unwrap();
    let mut harbour = Harbour {
        db,
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        base: server.base.clone(),
        pages: Vec::new(),
        seen: Seen::default(),
        end: Instant::now(),
    };
    // After the start, which makes the chat model only when there is no other.
    let embedder = format!(
        "INSERT INTO model_config (name, provider, model_id, endpoint, is_enabled, topics, topic_roles)
         VALUES ('embedder', 'ollama', 'nomic-embed-text', '{}', true, ARRAY['embedding'], '{{\"embedding\": \"primary\"}}')",
        model.url
    );
    sqlx::raw_sql(AssertSqlSafe(embedder))
        .execute(&harbour.db)
        .await
        .unwrap();
    sign_in(&harbour.db).await;
    prepare(&mut harbour).await;
    install_plugin(&harbour, work.path()).await;
    harbour.end = Instant::now() + time;
    let harbour = Arc::new(harbour);

    let people: Vec<_> = (0..PEOPLE)
        .map(|n| {
            let harbour = harbour.clone();
            tokio::spawn(async move { harbour.person(n).await })
        })
        .collect();
    let every = (time / 120).clamp(Duration::from_secs(5), Duration::from_mins(2));
    let mut samples = Vec::new();
    while Instant::now() < harbour.end {
        tokio::time::sleep(every).await;
        // A session lasts for an hour.
        sign_in(&harbour.db).await;
        samples.push(harbour.sample(&server, work.path()).await);
    }
    for person in people {
        if let Err(e) = person.await {
            harbour.seen.wrong(&format!("a person gave up: {e}"));
        }
    }
    let end = Instant::now() + Duration::from_mins(2);
    for (what, sql) in QUEUES {
        while harbour.number(sql).await > 0 {
            if Instant::now() > end {
                harbour.seen.wrong(&format!("left at the end: {what}"));
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    let log = std::fs::read_to_string(work.path().join("server.log")).unwrap();
    let wrong = harbour.seen.report(&samples, &log);
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

async fn sign_in(db: &PgPool) {
    for n in 0..PEOPLE {
        let id: String = sqlx::query_scalar("SELECT id::text FROM users WHERE username = $1")
            .bind(format!("user{n}"))
            .fetch_one(db)
            .await
            .unwrap();
        server::sign_in(db, &format!("user{n}"), &id, n == 0).await;
    }
}
