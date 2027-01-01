//! Upgrading an installation of the last Node version with its own Postgres.
//!
//! `fixtures/node-external.sql.xz` is a `pg_dump` of the database that version
//! left (commit 1375058221fc, 2026-12-24): migrated and seeded, one registered
//! user with a note, a task, a vault secret and an API token, then stopped.
//! `octipus migrate`, `octipus seed` and one start of the server must keep
//! every row, and the user's session, token, password, note and secret must
//! still work. An embedded (`PGlite`) installation is covered by
//! `embedded.rs`. Docker; the container is removed when the test ends.
#![cfg(unix)]
// Test-only helpers outside #[test] fns panic on setup failure by design.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::db_common as common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{DB, Pg, docker, repo_root};
use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use serde_json::{Value, json};

/// The session of the fixture's user. It lasts 60 years.
const SESSION: &str = "54c44638002b2b8145d864522d4c56ca4f20c330730cbf2419448e57a18a6a3b";
/// The API token the user created.
const API_TOKEN: &str = "octi_HDNxylRhSkD5OJnPhjBZYRw0uRY93fCAX05pMNdZbKs";
/// Migrations the Node version had applied.
const NODE_MIGRATIONS: usize = 214;
const JOURNAL: &str = "drizzle.__drizzle_migrations";
/// What a start writes, as it did under Node: capability checks, the
/// automatic MCP token with its audit row, the scheduled cleanup, queued jobs
/// and the scheduler's heartbeat.
const WRITTEN_BY_BOOT: [&str; 6] = [
    "public.api_tokens",
    "public.audit_log",
    "public.capabilities",
    "public.cleanup_audit_log",
    "public.kv_queue",
    "public.kv_store",
];

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn octipus(url: &str, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_octipus"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("ENV_FILE", "/dev/null")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url)
        .env("DATA_DIR", home.join("data"))
        .env("MASTER_KEY", "m".repeat(64))
        .env("JWT_SECRET", "j".repeat(64))
        .env("SESSION_SECRET", "s".repeat(64))
        .env("LOG_FORMAT", "json")
        .current_dir(repo_root());
    cmd
}

fn run(mut cmd: Command) -> String {
    let out = cmd.output().unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{}:\n{log}", out.status);
    log
}

fn load(pg: &Pg) {
    let dump: PathBuf =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/node-external.sql.xz");
    let mut xz = Command::new("xz")
        .arg("-dc")
        .arg(dump)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = Command::new("docker")
        .args(["exec", "-i", &pg.name, "psql", "-qX"])
        .args(["-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", DB])
        .stdin(xz.stdout.take().unwrap())
        .output()
        .unwrap();
    assert!(xz.wait().unwrap().success());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

type Tables = BTreeMap<String, Vec<Value>>;

/// Every row of every table, as JSON.
fn tables(pg: &Pg) -> Tables {
    let sql = "SELECT json_build_object('t', table_schema || '.' || table_name, 'rows', \
         (xpath('/row/r/text()', query_to_xml(format( \
           'select encode(convert_to(coalesce(json_agg(t)::text, ''[]''), ''UTF8''), ''hex'') as r from %I.%I t', \
           table_schema, table_name), false, true, '')))[1]::text) \
         FROM information_schema.tables \
         WHERE table_schema IN ('public', 'drizzle') AND table_type = 'BASE TABLE'";
    let out = docker(&[
        "exec", &pg.name, "psql", "-AtX", "-U", "postgres", "-d", DB, "-c", sql,
    ]);
    out.lines()
        .map(|line| {
            let v: Value = serde_json::from_str(line).unwrap();
            let hex = v["rows"].as_str().unwrap().as_bytes();
            let bytes: Vec<u8> = hex
                .chunks(2)
                .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
                .collect();
            (
                v["t"].as_str().unwrap().to_owned(),
                serde_json::from_slice(&bytes).unwrap(),
            )
        })
        .collect()
}

/// Rows of `before` that no row of `after` still holds. A migration may add
/// columns to a row, never change or drop what was in it.
fn lost<'a>(before: &'a [Value], after: &[Value]) -> Vec<&'a Value> {
    before
        .iter()
        .filter(|old| {
            let old = old.as_object().unwrap();
            !after
                .iter()
                .any(|new| old.iter().all(|(k, v)| new.get(k) == Some(v)))
        })
        .collect()
}

fn assert_kept(step: &str, before: &Tables, after: &Tables, except: &[&str]) {
    for (table, rows) in before {
        if except.contains(&table.as_str()) {
            continue;
        }
        let now = after
            .get(table)
            .unwrap_or_else(|| panic!("{step} dropped {table}"));
        let lost = lost(rows, now);
        assert!(lost.is_empty(), "{step} changed {table}: {lost:#?}");
    }
}

fn request(port: u16, head: &str, body: Option<&Value>) -> (u16, Value) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let body = body.map(Value::to_string).unwrap_or_default();
    write!(
        s,
        "{head}\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    s.read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (
        status,
        serde_json::from_str(body).unwrap_or_else(|_| json!(body)),
    )
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn serve(url: &str, home: &Path, log: &Path) -> (Server, u16) {
    let port = free_port();
    let mut cmd = octipus(url, home);
    cmd.arg("serve")
        .env("API_HOST", "127.0.0.1")
        .env("API_PORT", port.to_string())
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(log).unwrap())
        .stderr(Stdio::null());
    let mut server = Server(cmd.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_mins(1);
    // The child's own log line, so another program on the port is not mistaken for it.
    while !std::fs::read_to_string(log)
        .unwrap()
        .contains("octipus front listening")
    {
        let ended = server.0.try_wait().unwrap();
        assert!(
            ended.is_none() && Instant::now() < deadline,
            "not listening ({ended:?}):\n{}",
            std::fs::read_to_string(log).unwrap()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    (server, port)
}

#[test]
#[allow(clippy::too_many_lines)] // one upgrade, start to finish
fn upgrade_keeps_the_data_of_the_last_node_version() {
    let pg = Pg::start();
    load(&pg);
    let tmp = tempfile::tempdir().unwrap();
    let node = tables(&pg);
    assert_eq!(node[JOURNAL].len(), NODE_MIGRATIONS);
    assert_eq!(node["public.notes"].len(), 1);

    // migrate applies the migrations made since, and nothing else.
    let mut cmd = octipus(&pg.url, tmp.path());
    cmd.arg("migrate");
    run(cmd);
    let migrated = tables(&pg);
    let all = octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    assert_eq!(migrated[JOURNAL].len(), all.len());
    assert_kept("migrate", &node, &migrated, &[]);

    let mut cmd = octipus(&pg.url, tmp.path());
    cmd.arg("seed");
    run(cmd);
    let seeded = tables(&pg);
    // Only the uncustomized, built-in general role gains two tools.
    // Require both additions and preserve every existing tool and column.
    let mut expected = migrated.clone();
    let general = expected
        .get_mut("public.roles")
        .unwrap()
        .iter_mut()
        .find(|row| row["role"] == "general")
        .unwrap();
    assert_eq!(general["is_system"], true);
    assert_eq!(general["customized"], false);
    general["tool_ids"]
        .as_array_mut()
        .unwrap()
        .extend([json!("browser"), json!("visual")]);
    assert_kept("seed", &expected, &seeded, &["public.skills"]);
    // `seed` updates the text of the shipped skills. Which skills there are, and
    // every other column, stays.
    let shipped = |t: &Tables| {
        let mut rows = t["public.skills"].clone();
        for row in &mut rows {
            assert_eq!(row["is_system"], true);
            let row = row.as_object_mut().unwrap();
            for refreshed in ["content", "updated_at"] {
                row.remove(refreshed);
            }
        }
        rows
    };
    let (old, new) = (shipped(&migrated), shipped(&seeded));
    assert!(lost(&old, &new).is_empty(), "{:#?}", lost(&old, &new));

    let (server, port) = serve(&pg.url, tmp.path(), &tmp.path().join("serve.log"));
    let booted = tables(&pg);
    assert_kept("the first start", &seeded, &booted, &WRITTEN_BY_BOOT);
    for table in WRITTEN_BY_BOOT {
        assert!(booted[table].len() >= seeded[table].len(), "{table}");
    }

    // The user's session and API token, then a new login with the password.
    for token in [SESSION, API_TOKEN] {
        let auth = format!("Authorization: Bearer {token}");
        let (status, notes) = request(port, &format!("GET /api/notes HTTP/1.1\r\n{auth}"), None);
        assert_eq!(status, 200, "{notes}");
        assert_eq!(notes["notes"][0]["title"], "Note from Node", "{notes}");
        assert_eq!(
            notes["notes"][0]["body"], "Written by the Node backend. #kept",
            "{notes}"
        );
    }
    let auth = format!("Authorization: Bearer {SESSION}");
    let (status, tasks) = request(port, &format!("GET /api/tasks HTTP/1.1\r\n{auth}"), None);
    assert_eq!(status, 200, "{tasks}");
    assert!(tasks.to_string().contains("Task from Node"), "{tasks}");
    let login = |password: &str| {
        request(
            port,
            "POST /api/auth/login HTTP/1.1",
            Some(&json!({ "username": "upgrade_user", "password": password })),
        )
    };
    let (status, answer) = login("UpgradeFixture123!");
    assert_eq!(status, 200, "{answer}");
    assert_eq!(login("not-the-password").0, 401);
    drop(server);

    // The secret still decrypts with the same MASTER_KEY.
    let row = &booted["public.vault"][0];
    let text = |k: &str| row[k].as_str().unwrap();
    let secret = VaultKeys::new(&"m".repeat(64))
        .unwrap()
        .decrypt_row(
            VaultKeyRow {
                scope: text("scope"),
                user_id: text("user_id"),
                workspace_id: row["workspace_id"].as_str(),
            },
            &VaultCiphertext {
                encrypted_value: text("encrypted_value").into(),
                encryption_iv: text("encryption_iv").into(),
                encryption_auth_tag: text("encryption_auth_tag").into(),
                key_version: i32::try_from(row["key_version"].as_i64().unwrap()).unwrap(),
            },
        )
        .unwrap();
    assert_eq!(secret.plaintext, "kept-secret-value");
}

#[test]
fn a_changed_or_missing_row_is_reported() {
    let old = [
        json!({ "id": 1, "title": "a" }),
        json!({ "id": 2, "title": "b" }),
    ];
    let wider = [
        json!({ "id": 1, "title": "a", "added": null }),
        json!({ "id": 2, "title": "b", "added": 3 }),
    ];
    assert!(lost(&old, &wider).is_empty());
    assert_eq!(lost(&old, &wider[..1]), [&old[1]]);
    assert_eq!(
        lost(&old, &[wider[0].clone(), json!({ "id": 2, "title": "B" })]),
        [&old[1]]
    );
}
