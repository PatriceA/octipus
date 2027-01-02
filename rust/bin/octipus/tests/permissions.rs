//! Permissions between users (docs/plans/heavy-testing.md, step 2).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;
#[path = "permissions/expected.rs"]
mod expected;
#[path = "permissions/found.rs"]
mod found;
#[path = "permissions/requests.rs"]
mod requests;
#[path = "permissions/seed.rs"]
mod seed;
use crate::server;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use found::Found;
use seed::{Ids, MARK, Owner, one_of_everything};
use serde_json::{Map, Value, json};
use server::Server;
use server::gateway::Socket;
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

/// What the agents' tools ask about, by tool, is agreed to by everybody, so
/// that a refusal comes from the owner's name on the thing.
const AGREED: &[(&str, &str)] = &[
    ("artifacts", "write"),
    ("cases", "write"),
    ("companion", "execute"),
    ("companion", "write"),
    ("filesystem", "delete"),
    ("mail", "send"),
    ("messaging", "send_message"),
    ("messaging", "send_to_user"),
    ("notes", "import_calendar_meetings"),
    ("notes", "write_meeting_note"),
    ("records", "write"),
    ("scheduling", "write"),
    ("tasks", "write"),
];

async fn agree(db: &PgPool) {
    for (tool, action) in AGREED {
        let sql = format!(
            "INSERT INTO skill_permissions (user_id, skill_id, action, level)
             SELECT id, '{tool}', '{action}', 'ALLOW' FROM users"
        );
        exec(db, sql).await;
    }
}

/// Everybody is signed in, whatever the call before did to their session, and
/// nobody has called too often.
async fn sign_in(db: &PgPool) {
    let limits = "DELETE FROM kv_store WHERE key LIKE 'ratecount:%'";
    exec(db, limits.to_owned()).await;
    for (name, id, admin) in PEOPLE.iter().filter(|p| !p.1.is_empty()) {
        server::sign_in(db, name, id, *admin).await;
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
    part: usize,
    /// Her things in her own workspace, then in the shared one.
    sets: Vec<Ids>,
    rows: String,
    before: BTreeMap<String, String>,
    listeners: Vec<(&'static str, Socket)>,
    found: Found,
}

type Route = (String, &'static str, &'static str);

impl World {
    /// The agents' own tools, as routes: what `POST /api/tools/…/execute` runs
    /// for the person who asks. Their arguments go into the contract.
    async fn tools(&mut self) -> Vec<Route> {
        sign_in(&self.db).await;
        let list = ("GET".into(), "/api/tools/all".into(), None);
        let (_, text) = call(&self.http, &self.base, "bob", None, &list).await;
        let listed: Value = serde_json::from_str(&text).unwrap();
        let mut routes = Vec::new();
        for tool in listed["tools"].as_array().unwrap() {
            let (group, name) = (tool["toolId"].as_str().unwrap(), &tool["name"]);
            let name = name.as_str().unwrap();
            let name = name.strip_prefix(&format!("{group}__")).unwrap_or(name);
            let path = format!("/api/tools/{group}/tools/{name}/execute");
            let (args, names) = requests::arguments(group, name, tool);
            let body =
                json!({"type": "object", "required": ["args"], "properties": {"args": args}});
            self.contract["paths"][&path]["post"]["requestBody"]["content"] =
                json!({"application/json": {"schema": body}});
            let shown = if names { "{id}" } else { "" };
            routes.push((format!("TOOL {group}/{name}{shown}"), "POST", &*path.leak()));
        }
        routes
    }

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
        // Reading a skill counts the use in a write up to 5 s later. Let it
        // land in this baseline, not in a stranger's call after it.
        tokio::time::sleep(Duration::from_millis(5500)).await;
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

    /// Carol reads the shared room and keeps her place in it. She is there
    /// already, so `room.read` changes nothing, whenever it arrives.
    async fn carol_has_read(&mut self) {
        let (room, message) = (&self.sets[1]["sessions"], &self.sets[1]["messages"]);
        let carol = PEOPLE[2].1;
        let place = format!(
            "INSERT INTO room_reads (session_id, user_id, last_read_message_id)
               VALUES ('{room}', '{carol}', '{message}')
               ON CONFLICT (session_id, user_id) DO UPDATE SET last_read_message_id = '{message}'"
        );
        exec(&self.db, place).await;
        self.before = alices_rows(&self.db, &self.rows).await;
    }

    /// The same with the gateway's messages.
    async fn others_on_the_gateway(&mut self, callers: &[&'static str]) {
        sign_in(&self.db).await;
        let messages = self.messages.clone();
        let messages = messages.iter().filter(|(kind, _)| *kind != "auth");
        for (kind, schema) in messages.skip(self.part).step_by(PARTS) {
            let talk = callers.iter().map(|who| {
                let (base, sets) = (&self.base, &self.sets);
                async move {
                    let mut socket = Socket::open(base, who).await;
                    for ids in sets {
                        socket.send(&requests::frame(schema, kind, ids)).await;
                    }
                    (*who, socket.hear(Duration::from_secs(1)).await)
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
fn removes((operation, method, path): &Route) -> bool {
    *method == "DELETE"
        || operation.starts_with("TOOL ")
            && ["/delete_", "/archive_", "/remove_", "/cancel", "/unlink_"]
                .iter()
                .any(|name| operation.contains(name))
        || ["/archive", "/leave", "/logout", "/stop"]
            .iter()
            .any(|e| path.ends_with(e))
}

/// The calls go one after another, as what changed is the fault of the last
/// one. So they are dealt out to this many installs, which run side by side.
const PARTS: usize = 6;

/// The routes of this part. Those of one area (`/api/cases`, a group of tools)
/// stay together and in order: one makes what the next one reads.
fn dealt(all: Vec<Route>, part: usize) -> Vec<Route> {
    let area = |path: &str| {
        let path = path.strip_prefix("/api/").unwrap_or(path);
        let path = path.strip_prefix("tools/").unwrap_or(path);
        path.split('/').next().unwrap().to_owned()
    };
    let areas: BTreeSet<String> = all.iter().map(|r| area(r.2)).collect();
    let mine: BTreeSet<String> = areas.into_iter().skip(part).step_by(PARTS).collect();
    all.into_iter()
        .filter(|r| mine.contains(&area(r.2)))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_reaches_what_belongs_to_somebody_else() {
    let mut found = Found::default();
    for part in futures_util::future::join_all((0..PARTS).map(calls)).await {
        found.add(part);
    }
    // For reading: every answer.
    if let Ok(out) = std::env::var("PERMISSIONS_OUT") {
        std::fs::write(&out, &found.all).unwrap();
    }
    found.check();
}

/// What the calls of this part find, on an install of their own.
async fn calls(part: usize) -> Found {
    let (_pg, url, db) = common::start_pg().await;
    people(&db).await;
    let mut sets = Vec::new();
    // The agents' tools have their own things, as they delete them too.
    for (workspace, set) in [
        (HOME, "own"),
        (TEAM, "team"),
        (HOME, "owntools"),
        (TEAM, "teamtools"),
    ] {
        let owner = Owner {
            user: ALICE,
            workspace,
            organization: ORG,
            set,
        };
        sets.push(one_of_everything(&db, &owner).await);
    }
    agree(&db).await;
    let work = tempfile::tempdir().unwrap();
    let server = Server::start(
        &url,
        work.path(),
        &[
            ("OCTIPUS_CRON_OWNER", "off"),
            (
                "MODULES_ENABLED",
                "business,mail,scan-folders,protection,recall,inbox,artifacts,people,voice,channels",
            ),
        ],
    )
    .await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let messages = read_json("contract/ws-messages.schema.json");
    let rows = snapshot_sql(&db, &sets).await;
    let mut tool_sets = sets.split_off(2);
    let mut world = World {
        rows,
        db,
        http,
        base: server.base.clone(),
        contract: read_json("contract/openapi.json"),
        messages: messages["x-messages"]["clientToServer"]
            .as_object()
            .unwrap()
            .clone(),
        part,
        sets,
        before: BTreeMap::new(),
        listeners: Vec::new(),
        found: Found::default(),
    };
    let routes = octipus_api::native_route_table()
        .iter()
        .map(|r| (format!("{} {}", r.method, r.path), r.method, r.path))
        .collect();
    let routes = dealt(routes, part);
    let tools = dealt(world.tools().await, part);
    let some =
        |keep: &dyn Fn(&Route) -> bool| routes.iter().filter(|r| keep(r)).collect::<Vec<_>>();

    world.alice(&some(&|r| r.1 == "GET")).await;
    let strangers = ["bob", "carol", "guest", "nobody"];
    world.others(&strangers, &some(&|_| true)).await;
    std::mem::swap(&mut world.sets, &mut tool_sets);
    let (last, first): (Vec<_>, Vec<_>) = tools.iter().partition(|r| removes(r));
    world.others(&strangers[..3], &first).await;
    world.others(&strangers[..3], &last).await;
    world.alice(&first).await;
    world.alice(&last).await;
    std::mem::swap(&mut world.sets, &mut tool_sets);
    world.carol_has_read().await;
    world.others_on_the_gateway(&strangers).await;
    world.subscribe().await;
    // What everybody is told at first is not the fault of the next call.
    world
        .listen("WS after subscribing", Duration::from_secs(1))
        .await;
    world.alice(&some(&|r| r.1 != "GET" && !removes(r))).await;
    // Admins may do much with the install, so only what names a person's thing.
    world
        .others(&["admin"], &some(&|r| requests::personal(r.2)))
        .await;
    // A thing's parts before the thing.
    let mut last = some(&removes);
    last.sort_by_key(|r| std::cmp::Reverse(r.2.split('/').count()));
    world.alice(&last).await;
    world
        .listen("WS while alice works", Duration::from_secs(1))
        .await;

    if let Ok(out) = std::env::var("PERMISSIONS_OUT") {
        std::fs::copy(work.path().join("server.log"), format!("{out}.{part}.log")).unwrap();
    }
    world.found
}
