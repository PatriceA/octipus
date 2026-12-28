//! Permissions between users (docs/plans/heavy-testing.md, step 2).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../crates/octipus-api/tests/common/mod.rs"]
mod common;
#[path = "permissions/expected.rs"]
mod expected;
#[path = "permissions/found.rs"]
mod found;
#[path = "permissions/gateway.rs"]
mod gateway;
#[path = "permissions/requests.rs"]
mod requests;
#[path = "permissions/seed.rs"]
mod seed;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use found::Found;
use gateway::Socket;
use octipus_security::tokens::session_cache_key;
use seed::{Ids, MARK, Owner, one_of_everything};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

const ALICE: &str = "a11ce000-0000-4000-8000-000000000001";
const ORG: &str = "a11ce000-0000-4000-8000-0000000000cc";
const HOME: &str = "a11ce000-0000-4000-8000-0000000000aa";
const TEAM: &str = "a11ce000-0000-4000-8000-0000000000bb";

/// Everybody who calls: name, id, is an admin. `nobody` has no session.
const PEOPLE: &[(&str, &str, bool)] = &[
    ("alice", ALICE, false),
    ("bob", "b0b00000-0000-4000-8000-000000000002", false),
    ("carol", "ca501000-0000-4000-8000-000000000005", false),
    ("guest", "9e570000-0000-4000-8000-000000000003", false),
    ("admin", "ad000000-0000-4000-8000-000000000004", true),
    ("nobody", "", false),
];

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn exec(db: &PgPool, sql: String) {
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(db).await.unwrap();
}

/// Alice owns a personal and a shared workspace. Carol only reads the shared
/// one; the guest is in it with nothing opened for them; Bob is a stranger.
async fn people(db: &PgPool) {
    let mut sql = String::new();
    for (name, id, admin) in PEOPLE.iter().filter(|p| !p.1.is_empty()) {
        write!(
            sql,
            "INSERT INTO users (id, username, email, is_admin, is_active, password_hash)
               VALUES ('{id}', '{name}', '{name}@example.com', {admin}, true, 'x');"
        )
        .unwrap();
        let (home, title) = if *id == ALICE {
            (format!("'{HOME}'"), "alice-private home")
        } else {
            ("gen_random_uuid()".to_owned(), "Default")
        };
        write!(
            sql,
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
               VALUES ({home}, '{id}', 'default', '{title}', 'default', true, 'personal');"
        )
        .unwrap();
    }
    let (carol, guest) = (PEOPLE[2].1, PEOPLE[3].1);
    write!(
        sql,
        "INSERT INTO workspaces (id, slug, name, files_dir, kind, sponsor_user_id)
           VALUES ('{TEAM}', 'team', 'Team', 'team', 'shared', '{ALICE}');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
           ('{TEAM}', '{ALICE}', 'owner'), ('{TEAM}', '{carol}', 'viewer');
         INSERT INTO workspace_members (workspace_id, user_id, role, scope)
           VALUES ('{TEAM}', '{guest}', 'guest', '{{\"rooms\": [], \"folders\": []}}');
         INSERT INTO organizations (id, slug, name) VALUES ('{ORG}', 'harbour', 'alice-private organization');
         INSERT INTO org_members (org_id, user_id, role) VALUES ('{ORG}', '{ALICE}', 'org_admin');"
    )
    .unwrap();
    exec(db, sql).await;
}

/// Everybody is signed in, whatever the call before did to their session.
async fn sign_in(db: &PgPool) {
    let now = chrono::Utc::now();
    let iso =
        |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (name, id, admin) in PEOPLE.iter().filter(|p| !p.1.is_empty()) {
        let value = json!({"userId": id, "username": name, "isAdmin": admin, "createdAt": iso(now),
            "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now)});
        sqlx::query(
            "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')
             ON CONFLICT (key) DO UPDATE SET value = $2, expires_at = now() + interval '1 day'",
        )
        .bind(session_cache_key(name))
        .bind(value.to_string())
        .execute(db)
        .await
        .unwrap();
    }
}

/// The SQL of [`alices_rows`]: her rows, and how many rows name her things.
async fn snapshot_sql(db: &PgPool, sets: &[Ids]) -> String {
    let keys: BTreeMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT conrelid::regclass::text, a.attname::text FROM pg_constraint
           JOIN pg_attribute a ON a.attrelid = conrelid AND a.attnum = conkey[1] WHERE contype = 'p'",
    )
    .fetch_all(db)
    .await
    .unwrap()
    .into_iter()
    .collect();
    let mut parts = Vec::new();
    for table in sets[0].keys() {
        let Some(key) = keys.get(table) else { continue };
        let ids: Vec<String> = sets
            .iter()
            .filter_map(|s| s.get(table))
            .map(|id| format!("'{id}'"))
            .collect();
        parts.push(format!(
            "SELECT '{table}' AS t, md5(string_agg(x::text, '|' ORDER BY \"{key}\"::text)) || ' ' || count(*) AS v
               FROM {table} x WHERE \"{key}\"::text IN ({})",
            ids.join(", ")
        ));
    }
    let naming: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.table_name::text, c.column_name::text FROM information_schema.columns c
           JOIN information_schema.tables t USING (table_schema, table_name)
          WHERE c.table_schema = 'public' AND t.table_type = 'BASE TABLE'
            AND c.column_name IN ('user_id', 'owner_id', 'workspace_id', 'session_id')",
    )
    .fetch_all(db)
    .await
    .unwrap();
    for (table, column) in naming {
        let mut ids = vec![ALICE.to_owned(), HOME.into(), TEAM.into()];
        ids.extend(sets.iter().filter_map(|s| s.get("sessions").cloned()));
        let ids: Vec<String> = ids.iter().map(|id| format!("'{id}'")).collect();
        parts.push(format!(
            "SELECT '{table}.{column}', count(*)::text FROM {table} WHERE \"{column}\"::text IN ({})",
            ids.join(", ")
        ));
    }
    parts.join(" UNION ALL ")
}

async fn alices_rows(db: &PgPool, sql: &str) -> BTreeMap<String, String> {
    sqlx::query_as::<_, (String, Option<String>)>(AssertSqlSafe(sql.to_owned()))
        .fetch_all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|(t, v)| (t, v.unwrap_or_default()))
        .collect()
}

async fn start_server(url: &str, work: &std::path::Path) -> (Server, String) {
    for _ in 0..5 {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let log = std::fs::File::create(work.join("server.log")).unwrap();
        let mut server = Server(
            Command::new(env!("CARGO_BIN_EXE_octipus"))
                .env_clear()
                .current_dir(work)
                .arg("serve")
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", work)
                .env("NODE_ENV", "test")
                .env("LOG_FORMAT", "json")
                .env("STORAGE_MODE", "external")
                .env("DATABASE_URL", url)
                .env("DATA_DIR", work.join("data"))
                .env("WORKSPACE_PATH", work.join("workspace"))
                .env("DOCUMENTS_PATH", work.join("documents"))
                .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
                .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
                .env("SESSION_SECRET", "test-only-session-secret-0123456789")
                .env("OCTIPUS_CRON_OWNER", "off")
                .env(
                    "MODULES_ENABLED",
                    "business,mail,scan-folders,protection,recall,inbox,artifacts,people,voice,channels",
                )
                .env("API_HOST", "127.0.0.1")
                .env("API_PORT", port.to_string())
                .env("API_RATE_LIMIT_PER_MINUTE", "0")
                .env("RATE_LIMIT_MAX", "0")
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        let base = format!("http://127.0.0.1:{port}");
        let end = Instant::now() + Duration::from_mins(1);
        while Instant::now() < end && server.0.try_wait().unwrap().is_none() {
            let log = std::fs::read_to_string(work.join("server.log")).unwrap();
            if log.contains("octipus front listening") {
                return (server, base);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    panic!(
        "{}",
        std::fs::read_to_string(work.join("server.log")).unwrap()
    );
}

/// The status and what the first seconds of the answer held.
async fn call(
    http: &reqwest::Client,
    base: &str,
    who: &str,
    space: Option<&str>,
    (method, path, body): &(String, String, Option<Value>),
) -> (u16, String) {
    let mut request = http.request(method.parse().unwrap(), format!("{base}{path}"));
    if who != "nobody" {
        request = request.header("authorization", format!("Bearer {who}"));
    }
    if let Some(space) = space {
        request = request.header("x-octipus-workspace", space);
    }
    if let Some(body) = body {
        request = request
            .header("content-type", "application/json")
            .body(body.to_string());
    }
    let sent = tokio::time::timeout(Duration::from_secs(10), request.send()).await;
    let Ok(Ok(mut response)) = sent else {
        return (0, format!("{sent:?}"));
    };
    let status = response.status().as_u16();
    let mut text = Vec::new();
    let end = Instant::now() + Duration::from_secs(2);
    // A stream never ends: what it holds at once is enough.
    while let Ok(Ok(Some(chunk))) = tokio::time::timeout(
        end.saturating_duration_since(Instant::now())
            .min(Duration::from_millis(700)),
        response.chunk(),
    )
    .await
    {
        text.extend_from_slice(&chunk);
    }
    (status, String::from_utf8_lossy(&text).into_owned())
}

/// The running server, the rows of the first user, and what was found so far.
struct World {
    db: PgPool,
    http: reqwest::Client,
    base: String,
    contract: Value,
    /// The gateway's messages, by kind.
    messages: Map<String, Value>,
    /// Her things in her own workspace, then in the shared one.
    sets: Vec<Ids>,
    rows: String,
    before: BTreeMap<String, String>,
    listeners: Vec<(&'static str, Socket)>,
    found: Found,
}

type Route = (String, &'static str, &'static str);

impl World {
    /// The owner calls these. The others listen.
    async fn alice(&mut self, routes: &[&Route]) {
        let said = ["own", "team"].map(|set| format!("{MARK} {set} said"));
        for (operation, method, path) in routes {
            sign_in(&self.db).await;
            for ((ids, said), space) in self.sets.iter().zip(&said).zip([None, Some(TEAM)]) {
                let mut ids = ids.clone();
                ids.insert("text".into(), said.clone());
                let request = requests::request(&self.contract, method, path, &ids);
                let answer = call(&self.http, &self.base, "alice", space, &request).await;
                self.found
                    .answer("alice", operation, &request.1, space, &answer);
            }
            let on = format!("WS while alice calls {operation}");
            self.listen(&on, Duration::from_millis(5)).await;
        }
        self.before = alices_rows(&self.db, &self.rows).await;
    }

    async fn listen(&mut self, on: &str, time: Duration) {
        for (who, socket) in &mut self.listeners {
            let heard = socket.hear(time).await;
            self.found.answer(who, on, "/gateway", None, &(0, heard));
        }
    }

    /// These people call these with her ids, in their workspace and in hers.
    async fn others(&mut self, callers: &[&'static str], routes: &[&Route]) {
        for (operation, method, path) in routes {
            sign_in(&self.db).await;
            let made: Vec<_> = self
                .sets
                .iter()
                .map(|ids| requests::request(&self.contract, method, path, ids))
                .collect();
            let mut calls = Vec::new();
            for who in callers {
                for (request, home) in made.iter().zip([HOME, TEAM]) {
                    for space in [None, Some(home)] {
                        let (http, base) = (&self.http, &self.base);
                        calls.push(async move {
                            let answer = call(http, base, who, space, request).await;
                            (*who, space, &request.1, answer)
                        });
                    }
                }
            }
            for (who, space, url, answer) in futures_util::future::join_all(calls).await {
                self.found.answer(who, operation, url, space, &answer);
            }
            self.changes(callers, operation).await;
        }
    }

    /// The same with the gateway's messages.
    async fn others_on_the_gateway(&mut self, callers: &[&'static str]) {
        sign_in(&self.db).await;
        for (kind, schema) in self
            .messages
            .clone()
            .iter()
            .filter(|(kind, _)| *kind != "auth")
        {
            let talk = callers.iter().map(|who| {
                let (base, sets) = (&self.base, &self.sets);
                async move {
                    let mut socket = Socket::open(base, who).await;
                    for ids in sets {
                        socket.send(&requests::frame(schema, kind, ids)).await;
                    }
                    (*who, socket.hear(Duration::from_millis(300)).await)
                }
            });
            let operation = format!("WS {kind}");
            for (who, heard) in futures_util::future::join_all(talk).await {
                self.found
                    .answer(who, &operation, "/gateway", None, &(0, heard));
            }
            self.changes(callers, &operation).await;
        }
    }

    async fn changes(&mut self, callers: &[&str], operation: &str) {
        let after = alices_rows(&self.db, &self.rows).await;
        self.found
            .changes(&callers.join("+"), operation, &mut self.before, after);
    }

    /// Everybody asks for everything that happens to her things.
    async fn subscribe(&mut self) {
        sign_in(&self.db).await;
        for who in ["alice", "bob", "carol", "guest", "nobody", "admin"] {
            let mut socket = Socket::open(&self.base, who).await;
            for ids in &self.sets {
                for kind in [
                    "subscribe",
                    "space.subscribe",
                    "room.subscribe",
                    "doc.join",
                    "replay",
                ] {
                    socket
                        .send(&requests::frame(&self.messages[kind], kind, ids))
                        .await;
                }
                for one in requests::subscriptions(ids) {
                    socket.send(&one).await;
                }
                socket
                    .send(&json!({"type": "ping", "viewing": ids["sessions"]}))
                    .await;
            }
            self.listeners.push((who, socket));
        }
    }
}

fn read_json(path: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(common::repo().join(path)).unwrap()).unwrap()
}

/// Takes its things away, so the owner does it last.
fn removes((_, method, path): &Route) -> bool {
    *method == "DELETE"
        || ["/archive", "/leave", "/logout", "/stop"]
            .iter()
            .any(|e| path.ends_with(e))
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_reaches_what_belongs_to_somebody_else() {
    let (_pg, url, db) = common::start_pg().await;
    people(&db).await;
    let mut sets = Vec::new();
    for (workspace, set) in [(HOME, "own"), (TEAM, "team")] {
        let owner = Owner {
            user: ALICE,
            workspace,
            organization: ORG,
            set,
        };
        sets.push(one_of_everything(&db, &owner).await);
    }
    let work = tempfile::tempdir().unwrap();
    let (_server, base) = start_server(&url, work.path()).await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let messages = read_json("contract/ws-messages.schema.json");
    let mut world = World {
        rows: snapshot_sql(&db, &sets).await,
        db,
        http,
        base,
        contract: read_json("contract/openapi.json"),
        messages: messages["x-messages"]["clientToServer"]
            .as_object()
            .unwrap()
            .clone(),
        sets,
        before: BTreeMap::new(),
        listeners: Vec::new(),
        found: Found::default(),
    };
    let routes: Vec<Route> = octipus_api::native_route_table()
        .iter()
        .map(|r| (format!("{} {}", r.method, r.path), r.method, r.path))
        .collect();
    let some =
        |keep: &dyn Fn(&Route) -> bool| routes.iter().filter(|r| keep(r)).collect::<Vec<_>>();

    world.alice(&some(&|r| r.1 == "GET")).await;
    let strangers = ["bob", "carol", "guest", "nobody"];
    world.others(&strangers, &some(&|_| true)).await;
    world.others_on_the_gateway(&strangers).await;
    world.subscribe().await;
    world.alice(&some(&|r| r.1 != "GET" && !removes(r))).await;
    // Admins may do much with the install, so only what names a person's thing.
    world
        .others(&["admin"], &some(&|r| requests::personal(r.2)))
        .await;
    world.alice(&some(&removes)).await;
    world
        .listen("WS while alice works", Duration::from_secs(1))
        .await;

    // For reading: every answer, and the server's log.
    if let Ok(out) = std::env::var("PERMISSIONS_OUT") {
        std::fs::write(&out, &world.found.all).unwrap();
        std::fs::copy(work.path().join("server.log"), format!("{out}.log")).unwrap();
    }
    world.found.check();
}
