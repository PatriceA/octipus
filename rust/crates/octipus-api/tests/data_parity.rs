//! `data` tool parity: the same calls run through Node's handlers
//! (tests/data-peer.ts, src/tools/data/index.ts over the vault, postgres.js,
//! `SheetJS` and `PGlite`) and through [`octipus_tools::Data`] on
//! [`octipus_api::data_host::VaultDataHost`], each against its own copy of
//! one migrated and seeded database. Answers and the vault rows they touch
//! (access counts, `credential_accessed` audit rows) must be equal, with
//! `elapsedMs` and the workspace root masked. Both sides query the same
//! read-only `warehouse` database; Rust's `csv_query` runs on a `scratch`
//! database of the same server (Node: an in-process `PGlite`).
//!
//! `fixtures/data.json` is Node's result, recorded with
//! `RECORD_DATA_FIXTURE=1`, so the check outlives src/. Dates read from a
//! spreadsheet are local wall times, so the recorded replay only runs where
//! the local zone has Europe/Berlin's offsets (the recording host's).
//!
//! Needs Docker (label `octipus-rust-test=1`, removed on drop); the live
//! comparison also needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use chrono::{Local, Offset as _, TimeZone as _};
use octipus_api::data_host::VaultDataHost;
use octipus_security::vault::{VaultKeyRow, VaultKeys};
use octipus_tools::{Data, ToolContext, ToolGroup, WorkspaceConfig, call};
use serde_json::{Value, json};
use sqlx::PgPool;

const MASTER: &str = "test-only-master-key-0123456789abcdef";
const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "99999999-9999-4999-8999-999999999999";
/// The warehouse login's password, which must never reach an answer.
const SECRET: &str = "wh-s3cret!";

struct Env {
    _pg: common::Pg,
    node_url: String,
    rust_url: String,
    scratch: String,
    root: tempfile::TempDir,
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data.json")
}

fn op(user: &str, tool: &str, args: Value) -> Value {
    json!({ "ctx": { "userId": user, "workspaceId": null }, "tool": tool, "args": args })
}

fn sql(query: &str) -> Value {
    op(
        U1,
        "sql_query",
        json!({ "connection": "warehouse", "query": query }),
    )
}

fn csv(args: Value) -> Value {
    op(U1, "csv_query", args)
}

fn ops() -> Vec<Value> {
    vec![
        // Listing: user + system rows, sorted; another user sees system only.
        op(U1, "list_connections", json!({})),
        json!({ "ctx": { "userId": U1, "workspaceId": W1 }, "tool": "list_connections", "args": {} }),
        op(U2, "list_connections", json!({})),
        op("", "list_connections", json!({})),
        // Connection resolution.
        op(
            U1,
            "sql_query",
            json!({ "connection": "nope", "query": "select 1" }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": " warehouse ", "query": "select 1 as one" }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "restricted", "query": "select 1" }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "expired", "query": "select 1" }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "mysql", "query": "select 1" }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "blank", "query": "select 1" }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "refused", "query": "select 1" }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "badlogin", "query": "select 1" }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "shared", "query": "select current_database() as db" }),
        ),
        op(
            U2,
            "sql_query",
            json!({ "connection": "shared", "query": "select 2 as two" }),
        ),
        op(
            U2,
            "sql_query",
            json!({ "connection": "warehouse", "query": "select 1" }),
        ),
        json!({ "ctx": { "userId": U1, "workspaceId": W1 }, "tool": "sql_query", "args": { "connection": "team", "query": "select 1" } }),
        op(U1, "sql_query", json!({ "query": "select 1" })),
        // Values as postgres.js parses them.
        sql("select * from typed order by id"),
        sql("select * from typed where false"),
        op(
            U1,
            "sql_query",
            json!({ "connection": "warehouse", "query": "select $1::int + 1 as n, $2 as t, $3 as b, $4 as j", "params": ["41", 2.5, true, ["a", null]] }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "warehouse", "query": "select 'pw:' || $1 as leaked", "params": [SECRET] }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "warehouse", "query": "select $2" , "params": ["x"] }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "warehouse", "query": "select $1", "params": ["x", "y"] }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "warehouse", "query": "select n from generate_series(1, 9) n", "limit": 3.9 }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "warehouse", "query": "select repeat('x', 1000) as wide from generate_series(1, 300)", "limit": 5000 }),
        ),
        op(
            U1,
            "sql_query",
            json!({ "connection": "warehouse", "query": "select pg_sleep(3)", "timeout_ms": 10 }),
        ),
        sql("select $0"),
        sql("select 1 as a, 2 as a"),
        sql("select * from missing_table"),
        sql("select nextval('seq')"),
        sql("delete from typed"),
        sql("select 1; select 2"),
        sql("show TimeZone"),
        sql("explain select * from typed"),
        sql("table typed"),
        sql("values (1, 'a'), (2, null)"),
        // Workspace files.
        csv(json!({ "path": "sales.csv" })),
        csv(
            json!({ "path": "sales.csv", "query": "select region, sum(amount) as total, count(*) as n from data group by region order by region" }),
        ),
        csv(
            json!({ "path": "sales.csv", "query": "select * from sales order by 1", "table": " Sales ", "limit": 2 }),
        ),
        csv(
            json!({ "path": "sales.csv", "query": "select closed, signed, note from data where signed is not null order by signed" }),
        ),
        csv(json!({ "path": "sales.csv", "query": "select $1" })),
        csv(json!({ "path": "sales.csv", "query": "select $0" })),
        csv(json!({ "path": "sales.csv", "query": "drop table data" })),
        csv(json!({ "path": "sales.csv", "query": "select 1 from nowhere" })),
        csv(json!({ "path": "sales.csv", "table": "1bad" })),
        csv(json!({ "path": "quirks.csv" })),
        csv(json!({ "path": "bom.tsv" })),
        csv(json!({ "path": "semi.txt", "query": "select * from data" })),
        csv(json!({ "path": "book.xlsx" })),
        csv(
            json!({ "path": "book.xlsx", "sheet": "Q2 Totals", "query": "select item, qty * 2 as twice from data order by qty desc" }),
        ),
        csv(
            json!({ "path": "book.xlsx", "query": "select region, signed_on from data order by amount" }),
        ),
        csv(json!({ "path": "book.xlsx", "sheet": "Q3" })),
        csv(json!({ "path": "book.xlsx", "sheet": "" })),
        csv(json!({ "path": "notes.md" })),
        csv(json!({ "path": "missing.csv" })),
        csv(json!({ "path": "dir.csv" })),
        csv(json!({ "path": "../../../../escape.csv" })),
        op(U2, "csv_query", json!({ "path": "sales.csv" })),
        op("system", "csv_query", json!({ "path": "sales.csv" })),
        csv(json!({})),
        // Deviation: PGlite has no read-only guard; the shared scratch server does.
        csv(json!({ "path": "sales.csv", "query": LO_CREATE })),
    ]
}

/// Seeded vault rows: (owner, scope, workspace, name, value, tags,
/// allowed tools, expired).
type Secret = (
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
    String,
    &'static str,
    &'static str,
    bool,
);

fn secrets(warehouse: &str, port: &str) -> Vec<Secret> {
    vec![
        (
            U1,
            "user",
            None,
            "warehouse",
            warehouse.to_owned(),
            "{database,prod}",
            "{}",
            false,
        ),
        (
            U1,
            "user",
            None,
            "restricted",
            warehouse.to_owned(),
            "{database}",
            "{other}",
            false,
        ),
        (
            U1,
            "user",
            None,
            "expired",
            warehouse.to_owned(),
            "{database}",
            "{}",
            true,
        ),
        (
            U1,
            "user",
            None,
            "mysql",
            "mysql://u:p@h/db".to_owned(),
            "{database}",
            "{}",
            false,
        ),
        (
            U1,
            "user",
            None,
            "blank",
            "   ".to_owned(),
            "{database}",
            "{}",
            false,
        ),
        (
            U1,
            "user",
            None,
            "refused",
            "postgres://u:hidden-pw@127.0.0.1:1/x".to_owned(),
            "{database}",
            "{}",
            false,
        ),
        (
            U1,
            "user",
            None,
            "badlogin",
            format!("postgres://postgres:wrong@127.0.0.1:{port}/warehouse"),
            "{database}",
            "{}",
            false,
        ),
        (
            U1,
            "user",
            None,
            "api-key",
            "sk-not-a-db".to_owned(),
            "{llm}",
            "{}",
            false,
        ),
        (
            U1,
            "workspace",
            Some(W1),
            "team",
            warehouse.to_owned(),
            "{database}",
            "{}",
            false,
        ),
        (
            "system",
            "system",
            None,
            "shared",
            warehouse.to_owned(),
            "{database}",
            "{}",
            false,
        ),
        (
            "system",
            "system",
            None,
            "federation.identity",
            "x".to_owned(),
            "{database}",
            "{}",
            false,
        ),
    ]
}

const WAREHOUSE: &str = r#"
CREATE TABLE typed (id int PRIMARY KEY, i8 bigint, num numeric, f float8, ok boolean, t text,
  d date, ts timestamp, tz timestamptz, j json, jb jsonb, b bytea, ia int[], ta text[], i8a bigint[],
  u uuid, iv interval, nan float8, inf timestamptz, tm time, bc date);
INSERT INTO typed VALUES
  (1, 9007199254740993, 12.50, 1.5, true, 'it''s', '2024-02-29', '2024-03-31 02:30:00.123456',
   '2024-01-02 03:04:05.678+05:30', '{"b":1,"a":[1,2.0]}', '{"z":null,"1":"x"}', '\x0102ff', '{1,2,NULL}',
   '{"a b","c\"d",NULL}', '{9007199254740993}', '6f1c1d2e-0000-4000-8000-000000000001', '1 day 02:00',
   'NaN', 'infinity', '12:30:00', '0044-03-15 BC'),
  (2, -1, -0.001, -2.0e30, false, '', '1970-01-01', '1969-12-31 23:59:59', '1999-12-31 23:00:00+00',
   'null', '[]', '', '{}', '{}', NULL, NULL, '-1 mon', '-Infinity', '-infinity', '00:00:00', NULL),
  (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
CREATE SEQUENCE seq;
"#;

async fn env() -> Env {
    let (pg, url, pool) = common::start_pg().await;
    let port = url
        .rsplit(':')
        .next()
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    for db in ["warehouse", "scratch"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}")))
            .execute(&admin)
            .await
            .unwrap();
    }
    let wh = PgPool::connect(&url.replace("/octipus", "/warehouse"))
        .await
        .unwrap();
    sqlx::raw_sql(WAREHOUSE).execute(&wh).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE ROLE reader LOGIN PASSWORD '{SECRET}'; GRANT SELECT ON ALL TABLES IN SCHEMA public TO reader; GRANT USAGE ON SEQUENCE seq TO reader;")))
        .execute(&wh)
        .await
        .unwrap();
    wh.close().await;
    let warehouse = format!(
        "postgres://reader:{}@127.0.0.1:{port}/warehouse",
        SECRET.replace('!', "%21")
    );

    // Vault rows, sealed with the master key both sides use.
    let keys = VaultKeys::new(MASTER).unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}'), ('{U2}', 'u2', '{{}}');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W1}', '{U1}', 'personal', 'Team', 'team', 'team')"
    )))
    .execute(&pool)
    .await
    .unwrap();
    for (owner, scope, ws, name, value, tags, tools, expired) in secrets(&warehouse, &port) {
        let ct = keys
            .encrypt_for_row(
                VaultKeyRow {
                    scope,
                    user_id: owner,
                    workspace_id: ws,
                },
                &value,
            )
            .unwrap();
        sqlx::query(
            "INSERT INTO vault (user_id, scope, workspace_id, name, credential_type, encrypted_value,
               encryption_iv, encryption_auth_tag, key_version, description, tags, allowed_skills, expires_at)
             VALUES ($1, $2::vault_scope, $3::uuid, $4, 'password', $5, $6, $7, $8, $9, $10::text[], $11::text[],
               CASE WHEN $12 THEN now() - interval '1 day' END)",
        )
        .bind(owner)
        .bind(scope)
        .bind(ws)
        .bind(name)
        .bind(ct.encrypted_value)
        .bind(ct.encryption_iv)
        .bind(ct.encryption_auth_tag)
        .bind(ct.key_version)
        .bind((name == "warehouse").then_some("Analytics replica"))
        .bind(tags)
        .bind(tools)
        .bind(expired)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;
    for name in ["node_side", "rust_side"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE octipus"
        )))
        .execute(&admin)
        .await
        .unwrap();
    }
    admin.close().await;

    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{U1}/workspaces/default/files"));
    std::fs::create_dir_all(files.join("dir.csv")).unwrap();
    std::fs::write(
        files.join("sales.csv"),
        "Region,Amount,Closed,Signed,Note\nNorth,\"1,200.50\",TRUE,2024-01-15,first\nSouth,800,FALSE,01/03/2024 10:30,\nNorth,50%,TRUE,,\"say \"\"hi\"\"\"\n\nWest,(5),FALSE,2024-03-31 02:30:00,#N/A\n",
    )
    .unwrap();
    // Latin-1 decoding, ragged rows, duplicate and blank headers, mixed types.
    std::fs::write(
        files.join("quirks.csv"),
        b"Caf\xc3\xa9,Amount,Amount,,n,2024\r\nx,1,yes,  ,0x1A,10:30\r\ny,n/a,no\r\nz,3,true,a,1e3,1:23 pm,extra\r\n".as_slice(),
    )
    .unwrap();
    std::fs::write(
        files.join("bom.tsv"),
        "\u{feff}Name\tScore\nZoë\t1.5\nÅsa\t-2\n",
    )
    .unwrap();
    std::fs::write(files.join("semi.txt"), "sep=;\na;b\n1;x\n2;y\n").unwrap();
    std::fs::write(files.join("notes.md"), "# notes\n").unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data-book.xlsx"),
        files.join("book.xlsx"),
    )
    .unwrap();

    Env {
        _pg: pg,
        node_url: url.replace("/octipus", "/node_side"),
        rust_url: url.replace("/octipus", "/rust_side"),
        scratch: url.replace("/octipus", "/scratch"),
        root,
    }
}

fn node(env: &Env, ops: &[Value]) -> Vec<Value> {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    cmd.arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-api/tests/data-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", MASTER)
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("WORKSPACE_PATH", env.root.path())
        .env("DATABASE_URL", &env.node_url);
    // Spreadsheet dates are local wall times: the same zone as this process.
    if let Some(tz) = std::env::var_os("TZ") {
        cmd.env("TZ", tz);
    }
    let out = cmd
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "data peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust(env: &Env, db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let host = VaultDataHost::new(db.clone(), Arc::new(VaultKeys::new(MASTER).unwrap()));
    let workspace = WorkspaceConfig {
        root_path: env.root.path().to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    };
    let group: Arc<dyn ToolGroup> = Arc::new(Data::new(host, workspace, Some(env.scratch.clone())));
    let mut answers = Vec::new();
    for op in ops {
        if op["tool"] == "__metadata" {
            let handlers: Vec<Value> = group.handlers().iter().map(|handler| json!({
                "name": handler.name,
                "description": handler.description,
                "parameters": handler.parameters,
                "permissionAction": group.permission_action(handler, &serde_json::Map::new()),
            })).collect();
            let permissions: Vec<Value> = group
                .permissions()
                .iter()
                .map(|permission| {
                    json!({
                        "action": permission.action,
                        "description": permission.description,
                        "defaultLevel": match permission.default_level {
                            octipus_tools::permissions::Level::Allow => "ALLOW",
                            octipus_tools::permissions::Level::Ask => "ASK",
                            octipus_tools::permissions::Level::Deny => "DENY",
                        },
                        "dangerous": permission.dangerous,
                    })
                })
                .collect();
            answers.push(json!({ "result": { "id": group.id(), "handlers": handlers, "permissions": permissions } }));
            continue;
        }
        let ctx = ToolContext {
            agent_id: "agent-1".into(),
            user_id: op["ctx"]["userId"].as_str().unwrap().into(),
            workspace_id: op["ctx"]["workspaceId"].as_str().map(str::to_owned),
            role: "general".into(),
            ..ToolContext::default()
        };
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

/// The vault rows a read touches, and the audit rows it writes.
async fn rows(db: &PgPool) -> Value {
    let vault: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', user_id, scope::text, name, access_count, last_accessed_at IS NOT NULL)
           FROM vault ORDER BY user_id, scope, name",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let audit: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', a.user_id, a.action::text, a.resource_type, v.name, count(*))
           FROM audit_log a LEFT JOIN vault v ON v.id::text = a.resource_id
          GROUP BY a.user_id, a.action, a.resource_type, v.name ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap();
    json!({ "vault": vault, "audit": audit })
}

/// Time and place: `elapsedMs` and the workspace root.
fn mask(v: &Value, root: &Path) -> Value {
    let text = v.to_string().replace(&*root.to_string_lossy(), "<root>");
    let elapsed = regex::Regex::new(r#""elapsedMs":\d+"#).unwrap();
    let text = elapsed.replace_all(&text, r#""elapsedMs":0"#);
    // Node 26.13 appends the path to an async EISDIR read, 26.15 does not.
    let eisdir =
        regex::Regex::new(r"(EISDIR: illegal operation on a directory, read) '[^']*'").unwrap();
    serde_json::from_str(&eisdir.replace_all(&text, "$1")).unwrap()
}

fn snapshot(env: &Env, answers: Vec<Value>, rows: Value) -> Value {
    mask(
        &json!({ "answers": answers, "rows": rows }),
        env.root.path(),
    )
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/data.json (record with RECORD_DATA_FIXTURE=1)"),
    )
    .unwrap()
}

/// The recording host's zone: Europe/Berlin's winter and summer offsets.
fn berlin_offsets() -> bool {
    let off = |m| {
        Local
            .with_ymd_and_hms(2024, m, 1, 12, 0, 0)
            .unwrap()
            .offset()
            .fix()
            .local_minus_utc()
    };
    off(1) == 3600 && off(7) == 7200
}

const LO_CREATE: &str = "select lo_create(0) > 0 as made";

/// Answers Rust deliberately gives differently (plan handoff of item 3f-3):
/// index in [`ops`] and Rust's answer.
fn deviations() -> Vec<(usize, Value)> {
    let lo = ops()
        .iter()
        .position(|o| o["args"]["query"] == LO_CREATE)
        .unwrap();
    vec![(
        lo,
        json!({ "result": { "error": "cannot execute lo_create() in a read-only transaction" } }),
    )]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let env = env().await;
    let ops = ops();
    let node_answers = node(&env, &ops);
    let node_db = PgPool::connect(&env.node_url).await.unwrap();
    let got = snapshot(&env, node_answers, rows(&node_db).await);

    let rust_db = PgPool::connect(&env.rust_url).await.unwrap();
    let rust_got = snapshot(&env, rust(&env, &rust_db, &ops).await, rows(&rust_db).await);

    let deviations = deviations();
    let mut diffs = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        let (r, n) = (&rust_got["answers"][i], &got["answers"][i]);
        let want = deviations
            .iter()
            .find(|(k, _)| *k == i)
            .map_or(n, |(_, a)| a);
        if r != want {
            diffs.push(format!("op {i}: {op}\n  rust: {r}\n  want: {want}"));
        }
    }
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    assert_eq!(rust_got["rows"], got["rows"], "the rows differ");
    assert!(!got.to_string().contains(SECRET), "the password leaked");

    // Keep metadata out of the recorded answer fixture: compare registration
    // directly, including permission actions used by the shared executor.
    let metadata = [op(U1, "__metadata", json!({}))];
    let before = rows(&rust_db).await;
    let node_before = rows(&node_db).await;
    let rust_metadata = rust(&env, &rust_db, &metadata).await;
    let node_metadata = node(&env, &metadata);
    assert_eq!(
        rust_metadata[0]["result"]["handlers"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        rust_metadata[0]["result"]["permissions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        rust_metadata, node_metadata,
        "data registration contract differs"
    );
    assert_eq!(
        rows(&rust_db).await,
        before,
        "metadata touched Rust vault rows"
    );
    assert_eq!(
        rows(&node_db).await,
        node_before,
        "metadata touched Node vault rows"
    );

    if std::env::var_os("RECORD_DATA_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&got).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    if berlin_offsets() {
        assert_eq!(recorded(), got, "Node no longer gives the recorded answers");
    }
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    if !berlin_offsets() {
        eprintln!("skipped: the fixture's spreadsheet dates are Europe/Berlin wall times");
        return;
    }
    let env = env().await;
    let db = PgPool::connect(&env.rust_url).await.unwrap();
    let mut got = snapshot(&env, rust(&env, &db, &ops()).await, rows(&db).await);
    let mut want = recorded();
    for (i, answer) in deviations() {
        assert_eq!(got["answers"][i], answer, "deviation {i} changed");
        got["answers"][i] = Value::Null;
        want["answers"][i] = Value::Null;
    }
    assert_eq!(got, want);
}

/// Without a scratch database the schema mode still answers; a query says why not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn csv_query_without_a_scratch_database() {
    let root = tempfile::tempdir().unwrap();
    let files = root
        .path()
        .join(format!("users/{U1}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("t.csv"), "a,b\n1,x\n").unwrap();
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    let host = VaultDataHost::new(db, Arc::new(VaultKeys::new(MASTER).unwrap()));
    let workspace = WorkspaceConfig {
        root_path: root.path().to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    };
    let group: Arc<dyn ToolGroup> = Arc::new(Data::new(host, workspace, None));
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: U1.into(),
        ..ToolContext::default()
    };
    let run = |args: Value| {
        let (g, ctx) = (Arc::clone(&group), ctx.clone());
        tokio::task::spawn_blocking(move || {
            call(g.as_ref(), "csv_query", args.as_object().unwrap(), &ctx).unwrap()
        })
    };
    let schema = run(json!({ "path": "t.csv" })).await.unwrap();
    assert_eq!(
        schema["columns"],
        json!([{ "name": "a", "type": "numeric" }, { "name": "b", "type": "text" }])
    );
    assert_eq!(
        run(json!({ "path": "t.csv", "query": "select * from data" }))
            .await
            .unwrap(),
        json!({ "error": octipus_tools::data::NO_SCRATCH })
    );
}

/// Scratch queries must stay read-only and leave no tables after success or error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scratch_queries_rollback_and_recover_after_errors() {
    let env = env().await;
    let db = PgPool::connect(&env.rust_url).await.unwrap();
    let scratch = PgPool::connect(&env.scratch).await.unwrap();
    let before = rows(&db).await;
    let calls = [
        csv(
            json!({ "path": "sales.csv", "query": "select current_setting('transaction_read_only') as mode" }),
        ),
        csv(json!({ "path": "sales.csv", "query": "select 1/0" })),
        csv(
            json!({ "path": "sales.csv", "query": "with changed as (delete from data returning *) select * from changed" }),
        ),
        csv(json!({ "path": "semi.txt", "query": "select count(*)::int as n from data" })),
        csv(json!({ "path": "sales.csv", "query": "select count(*)::int as n from data" })),
    ];
    let got = rust(&env, &db, &calls).await;
    assert_eq!(got[0]["result"]["rows"], json!([["on"]]));
    assert_eq!(got[1]["result"]["error"], "division by zero");
    assert_eq!(
        got[2]["result"]["error"],
        "Read-only queries only: DELETE is not allowed. Use SELECT / WITH / EXPLAIN / SHOW."
    );
    assert_eq!(got[3]["result"]["rows"], json!([[2]]));
    assert_eq!(got[4]["result"]["rows"], json!([[4]]));
    assert_eq!(
        rows(&db).await,
        before,
        "CSV reads must not touch the vault"
    );
    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_class WHERE relname = 'data' AND relkind = 'r'",
    )
    .fetch_one(&scratch)
    .await
    .unwrap();
    assert_eq!(leaked, 0, "scratch table survived its query connection");
    scratch.close().await;
    db.close().await;
}
