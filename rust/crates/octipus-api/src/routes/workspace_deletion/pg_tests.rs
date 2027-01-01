//! Deleting a workspace against a throwaway Postgres (Docker): every table
//! that can hold a row of one is filled for the workspace that goes, for
//! another of the same owner, for entries of no workspace, for a shared space
//! and for somebody else.
// Each test is one ordered scenario against one container.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_core::config::Env;
use octipus_security::tokens::{hash_api_token, session_cache_key};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool, Row as _};
use tower::ServiceExt as _;
use tracing::instrument::WithSubscriber as _;

use super::purge::{GLOBAL, Rule, TABLES};
use crate::AppState;
use crate::pipeline::Native;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";

const ALL_TOKEN: &str = "octi_1111111111111111111111111111111111111111";
const WRITE_TOKEN: &str = "octi_2222222222222222222222222222222222222222";
const READ_TOKEN: &str = "octi_3333333333333333333333333333333333333333";

/// One owner's content: a workspace, or none. Every id of it starts with
/// `mark`, so a row that names any of them is found by its text.
#[derive(Clone, Copy)]
struct Scope {
    mark: &'static str,
    user: &'static str,
    /// `personal`, `shared` or none.
    kind: Option<&'static str>,
    default: bool,
}

const GOES: Scope = Scope {
    mark: "dddddddd",
    user: ALICE,
    kind: Some("personal"),
    default: false,
};
const HOME: Scope = Scope {
    mark: "aaaaaaa0",
    user: ALICE,
    kind: Some("personal"),
    default: true,
};
const NONE: Scope = Scope {
    mark: "aaaaaaa1",
    user: ALICE,
    kind: None,
    default: false,
};
const SPACE: Scope = Scope {
    mark: "aaaaaaa2",
    user: ALICE,
    kind: Some("shared"),
    default: false,
};
const BOBS: Scope = Scope {
    mark: "bbbbbbb0",
    user: BOB,
    kind: Some("personal"),
    default: true,
};

impl Scope {
    /// The id of this scope's row in `table`.
    fn id(self, table: &str) -> String {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(table.as_bytes());
        let tail = digest.iter().take(10).fold(String::new(), |mut s, b| {
            write!(s, "{b:02x}").unwrap();
            s
        });
        format!(
            "{}-{}-4{}-8{}-{}",
            self.mark,
            &tail[..4],
            &tail[4..7],
            &tail[7..10],
            &tail[8..20]
        )
    }

    fn ws(self) -> String {
        self.id("workspaces")
    }
}

/// The table a column names a row of, where no foreign key says so.
fn named(table: &str, column: &str) -> Option<&'static str> {
    Some(match column {
        // Here a run is not a chat.
        "run_id" if matches!(table, "inline_ui_blocks" | "agent_events") => return None,
        "session_id" | "root_session_id" | "run_id" => "sessions",
        "workspace_id" => "workspaces",
        "pipeline_id" => "pipelines",
        "goal_id" => "companion_goals",
        "agent_id" | "root_agent_id" => "agents",
        _ => return None,
    })
}

/// Values a check, or the meaning of the table, asks for.
#[allow(clippy::match_same_arms)] // by table, not by value
fn special(s: Scope, table: &str, column: &str) -> Option<String> {
    let q = |v: &str| Some(format!("'{v}'"));
    match (table, column) {
        ("agents", "status") => q("completed"),
        ("background_jobs", "status") => q("done"),
        ("agent_approvals" | "note_edit_proposals", "status") => q("pending"),
        ("artifact_agent_refresh", "owner_user_id") => q(s.user),
        ("audit_log", "action") => q("tool_executed"),
        ("audit_log", "details") => q(r#"{"toolId":"x","reason":"a secret of the chat"}"#),
        ("case_links", "entity_type") | ("knowledge_links", "from_type" | "to_type") => q("note"),
        ("case_links", "entity_id") | ("knowledge_links", "from_id" | "to_id") => q(&s.id("notes")),
        ("channel_deliveries", "meta") | ("notifications", "metadata") => Some(format!(
            "jsonb_build_object('sessionId', '{}')",
            s.id("sessions")
        )),
        ("companion_actions" | "companion_wakes" | "swarm_nodes", "status" | "state") => {
            q("completed")
        }
        ("companion_actions", "kind") => q("message_session"),
        ("companion_activations", "status") => q("reconciled"),
        ("companion_goals", "acceptance_criteria") => q(r#"["done"]"#),
        ("companion_goals", "state") => q("completed"),
        ("companion_incidents", "state") => q("resolved"),
        ("companion_reports", "decision") => q("recorded"),
        ("companion_session_links", "origin") => q("adopted"),
        ("companion_session_links", "ownership") => q("owner"),
        ("companion_suggestions", "state") | ("cases", "status") => q("open"),
        ("docker_project_owners", "workspace_id") => q(&s.ws()),
        ("email_triage_labels" | "email_handled", "message_id") => q(&s.id("mail_messages")),
        ("email_triage_labels" | "email_handled", "provider") => q("imap"),
        ("email_index" | "email_index_state" | "email_snoozes", "provider") => {
            q(&format!("imap:{}", s.id("mail_accounts")))
        }
        ("embeddings", "source_id") => Some(format!("'note:{}'", s.id("notes"))),
        ("file_leases", "holder_kind") => q("agent"),
        ("index_backlog", "kind") => q("note"),
        ("index_backlog", "source_id") => q(&s.id("notes")),
        ("monitors", "interval_seconds") => Some("60".into()),
        ("monitors", "status") => q("completed"),
        ("note_revisions", "origin") => q("live"),
        ("pipelines", "status") => q("completed"),
        ("room_feedback", "value") => Some("1".into()),
        ("self_changes", "kind") => q("skill"),
        ("session_pull_requests", "source") => q("agent"),
        ("session_settle_log", "action") => q("clean_worktrees"),
        ("session_settle_log", "outcome") => q("done"),
        ("sessions", "context") => q(r#"{"private":"text"}"#),
        ("skill_selections", "scope") if s.kind.is_some() => q(&format!("workspace:{}", s.ws())),
        ("skill_selections", "scope") => q(&s.id("sessions")),
        ("skill_selections", "mode") if s.kind.is_some() => q("always"),
        ("skill_selections", "mode") => q("session"),
        ("space_member_notices" | "spend_budgets", "period") => q("month"),
        ("space_connections", "transport") => q("stdio"),
        ("space_connections", "protection_level") => Some("1".into()),
        ("space_memory", "author_kind") => q("member"),
        ("spend_budgets", "limit_usd") => Some("5".into()),
        ("spend_budgets", "scope_kind") => q("workspace"),
        ("spend_budgets", "scope_ref") => q(&s.ws()),
        ("tool_actions", "status") => q("completed"),
        ("workspace_models", "scope") => q("topic"),
        ("workspace_models", "slot") => q("primary"),
        ("workspace_invites" | "workspace_members", "role") => q("viewer"),
        ("scan_folders" | "workspace_repos" | "workspace_project_repos", "path" | "root_path") => {
            Some(format!("'/srv/{}'", s.mark))
        }
        _ => None,
    }
}

struct Column {
    name: String,
    ty: String,
    udt: String,
    required: bool,
    target: Option<String>,
}

async fn columns(pool: &PgPool, table: &str) -> Vec<Column> {
    sqlx::query(
        "SELECT a.attname::text AS name, format_type(a.atttypid, a.atttypmod) AS ty, t.typtype::text AS udt,
                a.attnotnull AND NOT a.atthasdef AND a.attidentity = '' AS required,
                (SELECT c.confrelid::regclass::text FROM pg_constraint c WHERE c.contype = 'f' AND c.conrelid = a.attrelid
                   AND c.conkey = ARRAY[a.attnum] LIMIT 1) AS target
           FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid
          WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped AND a.attgenerated = '' ORDER BY a.attnum",
    )
    .bind(table)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|r| Column {
        name: r.get("name"),
        ty: r.get("ty"),
        udt: r.get("udt"),
        required: r.get("required"),
        target: r.get("target"),
    })
    .collect()
}

/// The SQL that inserts one row of `s` into `table`; `None` when the scope
/// cannot have one.
fn row(s: Scope, table: &str, columns: &[Column]) -> Option<String> {
    let (mut names, mut values) = (Vec::new(), Vec::new());
    for c in columns {
        let target = c.target.as_deref().or_else(|| named(table, &c.name));
        let value = if c.name == "id" && matches!(c.ty.as_str(), "uuid" | "text") {
            format!("'{}'", s.id(table))
        } else if let Some(v) = special(s, table, &c.name) {
            v
        } else if target == Some("workspaces") {
            match (s.kind, c.required) {
                (Some(_), _) => format!("'{}'", s.ws()),
                (None, true) => return None,
                (None, false) => continue,
            }
        } else if target == Some("users") || c.name == "user_id" || c.name == "owner_user_id" {
            format!("'{}'", s.user)
        } else if target == Some("plugin_packages") {
            "'plugin'".to_owned()
        } else if target == Some(table)
            || matches!(
                target,
                Some("organizations" | "swarm_nodes" | "recurring_tasks")
            )
        {
            continue;
        } else if let Some(target) = target {
            if matches!(
                (s.kind, target),
                (
                    None,
                    "companion_goals"
                        | "companion_settings"
                        | "companion_actions"
                        | "artifacts"
                        | "artifact_data_sources"
                )
            ) {
                if c.required {
                    return None;
                }
                continue;
            }
            format!("'{}'", s.id(target))
        } else if !c.required {
            continue;
        } else if c.udt == "e" {
            format!("(enum_range(NULL::{}))[1]", c.ty)
        } else {
            match c.ty.as_str() {
                "uuid" => format!("'{}'", s.id(&format!("{table}.{}", c.name))),
                "text" => format!("'{}-{}'", s.mark, c.name),
                "jsonb" => "'[]'".to_owned(),
                "vector" => "'[0.5]'".to_owned(),
                "bytea" => "'raw'".to_owned(),
                "boolean" => "false".to_owned(),
                ty if ty.starts_with("timestamp") => "'2026-12-01T00:00:00Z'".to_owned(),
                ty if ty.ends_with("[]") => "'{}'".to_owned(),
                _ => "1".to_owned(),
            }
        };
        names.push(format!("\"{}\"", c.name));
        values.push(value);
    }
    Some(format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        names.join(", "),
        values.join(", ")
    ))
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{e}: {sql}"));
}

/// The parents of listed tables that hold no workspace themselves.
const PARENTS: &[&str] = &["messages", "hooks", "mail_accounts", "mail_messages"];

/// A row of every scope in every table of the decision list. The rows go in
/// as soon as the rows they name are there.
async fn fill(pool: &PgPool, scopes: &[Scope]) -> BTreeSet<String> {
    exec(
        pool,
        "INSERT INTO plugin_packages (name, version, manifest) VALUES ('plugin', '1', '{}')",
    )
    .await;
    let mut open = Vec::new();
    for s in scopes {
        if let Some(kind) = s.kind {
            let owner = if kind == "personal" {
                format!("'{}'", s.user)
            } else {
                "NULL".into()
            };
            exec(
                pool,
                &format!(
                    "INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
                 VALUES ('{0}', {owner}, '{1}', 'Work {1}', '{0}', {2}, '{kind}')",
                    s.ws(),
                    s.mark,
                    s.default
                ),
            )
            .await;
        }
        let tables = TABLES
            .iter()
            .map(|(t, _)| *t)
            .chain(PARENTS.iter().copied());
        for table in tables.collect::<BTreeSet<_>>() {
            if table == "workspace_deletions" {
                continue;
            }
            if let Some(sql) = row(*s, table, &columns(pool, table).await) {
                open.push((table.to_owned(), s.mark, sql));
            }
        }
    }
    let mut filled = BTreeSet::new();
    loop {
        let (mut left, mut errors) = (Vec::new(), String::new());
        let before = open.len();
        for (table, mark, sql) in open {
            match sqlx::raw_sql(AssertSqlSafe(sql.clone()))
                .execute(pool)
                .await
            {
                Ok(_) => {
                    if mark == GOES.mark {
                        filled.insert(table);
                    }
                }
                Err(e) => {
                    writeln!(errors, "{e}: {sql}").unwrap();
                    left.push((table, mark, sql));
                }
            }
        }
        if left.is_empty() {
            return filled;
        }
        assert!(left.len() < before, "cannot be filled:\n{errors}");
        open = left;
    }
}

/// Every row of every table, as text.
async fn all_rows(pool: &PgPool) -> BTreeMap<String, BTreeSet<String>> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut out = BTreeMap::new();
    for table in tables {
        let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT to_jsonb(t)::text FROM \"{table}\" t"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        out.insert(table, rows.into_iter().collect());
    }
    out
}

struct World {
    pg: common::Pg,
    pool: PgPool,
    state: Arc<AppState>,
    app: Router,
    root: tempfile::TempDir,
}

impl World {
    /// The people and the settings; the folders are in `root`.
    async fn new() -> Self {
        let (pg, _url, pool) = common::start_pg().await;
        let root = tempfile::tempdir().unwrap();
        let at = |p: &str| {
            root.path()
                .canonicalize()
                .unwrap()
                .join(p)
                .display()
                .to_string()
        };
        exec(&pool, &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', true), ('{BOB}', 'bob', false);
             INSERT INTO settings (key, value, value_type, category) VALUES
               ('workspace.rootPath', '{}', 'string', 'test'), ('workspace.documentsPath', '{}', 'string', 'test'),
               ('artifacts.bundlesDir', '{}', 'string', 'test'), ('backup.path', '{}', 'string', 'test');",
            at("data"), at("documents"), at("bundles"), at("backups"))).await;
        for (token, user, agent) in [
            ("alice", ALICE, None),
            ("bob", BOB, None),
            ("mcp", ALICE, Some("Mobile: Octipus MCP server")),
        ] {
            let now = chrono::Utc::now();
            let iso = |d: chrono::DateTime<chrono::Utc>| {
                d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            };
            let mut value = json!({
                "userId": user, "username": token, "isAdmin": user == ALICE, "createdAt": iso(now),
                "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
            });
            if let Some(agent) = agent {
                value["userAgent"] = json!(agent);
            }
            sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
                .bind(session_cache_key(token))
                .bind(value.to_string())
                .execute(&pool)
                .await
                .unwrap();
        }
        std::fs::create_dir(at("data")).unwrap();
        let (state, app) = server(&pool);
        Self {
            pg,
            pool,
            state,
            app,
            root,
        }
    }

    /// With Alice's default workspace and the one that goes, both empty.
    async fn small() -> Self {
        let w = Self::new().await;
        for s in [HOME, GOES, BOBS] {
            exec(
                &w.pool,
                &format!(
                    "INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
                 VALUES ('{0}', '{1}', '{2}', 'Work {2}', '{0}', {3}, 'personal')",
                    s.ws(),
                    s.user,
                    s.mark,
                    s.default
                ),
            )
            .await;
        }
        w
    }

    /// A server that was just started: it knows what is stored and no more.
    fn restart(&mut self) {
        (self.state, self.app) = server(&self.pool);
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(path)
    }

    fn home(&self, s: Scope) -> PathBuf {
        self.at(&format!("data/users/{}/workspaces/{}", s.user, s.ws()))
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        who: &str,
        ws: Scope,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-octipus-workspace", ws.ws())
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
        if uri.ends_with("/deletion") && status.is_success() {
            assert_eq!(res.headers()["cache-control"], "no-store");
        }
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn preview(&self) -> Value {
        let (status, body) = self
            .send(
                "GET",
                &format!("{}/deletion", uri(GOES)),
                "alice",
                HOME,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn delete(&self, preview: &Value) -> (StatusCode, Value) {
        let body = json!({ "digest": preview["digest"], "name": preview["name"] });
        self.send("DELETE", &uri(GOES), "alice", HOME, Some(body))
            .await
    }

    /// The state once nobody works on it any more; the preview when the
    /// workspace is there again.
    async fn settled(&self) -> Value {
        for _ in 0..600 {
            // First, so that the answer has what that try left.
            let failed = self
                .texts("SELECT attempts::text FROM workspace_deletions WHERE attempts > 0")
                .await;
            let body = self.preview().await;
            if matches!(body["state"].as_str(), None | Some("done")) || !failed.is_empty() {
                return body;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("it is still being deleted");
    }

    /// Agree to what is shown; the state it ends in.
    async fn delete_now(&self) -> Value {
        let (status, body) = self.delete(&self.preview().await).await;
        assert_eq!(
            (status, &body["state"]),
            (StatusCode::ACCEPTED, &json!("stopping")),
            "{body}"
        );
        self.settled().await
    }

    /// Later, when what failed is tried again.
    async fn sweep_later(&self) {
        exec(
            &self.pool,
            "UPDATE workspace_deletions SET created_at = created_at - interval '1 hour',
             files_at = files_at - interval '1 hour', tried_at = tried_at - interval '1 hour'",
        )
        .await;
        super::sweep(&self.state).await;
    }

    /// The try before may hold its lock a moment longer.
    async fn sweep_until_done(&self) {
        for _ in 0..100 {
            self.sweep_later().await;
            if self.preview().await["state"] == "done" {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{}", self.preview().await);
    }

    async fn texts(&self, sql: &str) -> Vec<String> {
        sqlx::query_scalar(AssertSqlSafe(sql.to_owned()))
            .fetch_all(&self.pool)
            .await
            .unwrap_or_else(|e| panic!("{e}: {sql}"))
    }

    async fn end(self) {
        self.pool.close().await;
        drop(self.pg);
    }
}

fn server(pool: &PgPool) -> (Arc<AppState>, Router) {
    let native = Native::new(
        pool.clone(),
        Env::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    );
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(native));
    (Arc::clone(&state), crate::router(state))
}

fn uri(s: Scope) -> String {
    format!("/api/me/workspaces/{}", s.ws())
}

fn write(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "text").unwrap();
}

/// Every table needs a decision: do its rows go with the workspace?
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_table_of_a_workspace_has_a_decision() {
    let (pg, _url, pool) = common::start_pg().await;
    let all: BTreeSet<String> = all_rows(&pool).await.into_keys().collect();
    let decided: BTreeSet<&str> = TABLES
        .iter()
        .map(|(t, _)| *t)
        .chain(GLOBAL.iter().copied())
        .collect();
    assert_eq!(
        decided.len(),
        TABLES.len() + GLOBAL.len(),
        "a table is listed twice"
    );
    let missing: Vec<&String> = all
        .iter()
        .filter(|t| !decided.contains(t.as_str()) && !t.contains("migration"))
        .collect();
    assert!(
        missing.is_empty(),
        "decide in workspace_deletion/purge.rs what happens to {missing:?} when a workspace is deleted"
    );
    let holders: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT table_name::text FROM information_schema.columns
          WHERE table_schema = 'public' AND column_name ~ '(^|_)(workspace|session|pipeline|goal)_id$'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        !holders.iter().any(|t| GLOBAL.contains(&t.as_str())),
        "a table that names a workspace or a chat is not global"
    );

    // `Cascade` is what the database does, not a wish.
    let cascades: BTreeSet<String> = sqlx::query_scalar(
        "SELECT DISTINCT conrelid::regclass::text FROM pg_constraint WHERE contype = 'f' AND confdeltype = 'c'",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
    .into_iter()
    .collect();
    for (table, rule) in TABLES
        .iter()
        .copied()
        .chain(GLOBAL.iter().map(|t| (*t, Rule::Keep)))
    {
        let there: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(there.is_some(), "{table} is not a table");
        if matches!(rule, Rule::Cascade) {
            assert!(cascades.contains(table), "{table} does not cascade");
        }
    }
    pool.close().await;
    drop(pg);
}

/// Nothing of the workspace is left but the usage and the audit log without
/// its texts, and every other row is what it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn everything_of_the_workspace_goes_and_nothing_else() {
    let mut w = World::new().await;
    let filled = fill(&w.pool, &[GOES, HOME, NONE, SPACE, BOBS]).await;
    for (table, _) in TABLES {
        assert!(
            filled.contains(*table) || *table == "workspace_deletions",
            "{table} was not filled"
        );
    }
    exec(&w.pool, &format!(
        "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag)
           SELECT 'system', 'system', 'mail:' || id || ':incoming', 'api_key', 'x', 'x', 'x' FROM mail_accounts;
         UPDATE vault SET user_id = '{ALICE}' WHERE scope = 'user' AND workspace_id IS NULL;
         INSERT INTO skill_selections (user_id, skill_id, scope, mode) VALUES
           ('{ALICE}', 'shipped', '{0}', 'session'), ('{ALICE}', '{1}', '', 'always'), ('{ALICE}', 'shipped', '', 'always');",
        GOES.id("sessions"), GOES.id("skills"))).await;
    let before = all_rows(&w.pool).await;
    let shown = w.preview().await;
    let numbers: BTreeMap<&str, i64> = shown["counts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["kind"].as_str().unwrap(), c["count"].as_i64().unwrap()))
        .collect();
    for (kind, table) in [
        ("chats", "sessions"),
        ("notes", "notes"),
        ("documents", "documents"),
        ("tasks", "tasks"),
        ("taskLists", "task_lists"),
        ("memoryFacts", "memories"),
        ("skills", "skills"),
        ("skillProposals", "skill_proposals"),
        ("artifacts", "artifacts"),
        ("schedules", "hooks"),
        ("pipelines", "pipelines"),
        ("mailAccounts", "mail_accounts"),
        ("mailMessages", "mail_messages"),
        ("contacts", "contacts"),
        ("cases", "cases"),
        ("records", "records"),
        ("recordTypes", "record_types"),
        ("repositories", "workspace_repos"),
        ("companionGoals", "companion_goals"),
        ("channelLinks", "group_channels"),
    ] {
        assert_eq!(numbers.get(kind), Some(&1), "{kind}: {shown}");
        assert_eq!(
            before[table]
                .iter()
                .filter(|r| r.contains(&format!("\"id\": \"{}\"", GOES.id(table))))
                .count(),
            1,
            "{table}"
        );
    }
    assert_eq!(numbers["secrets"], 1);
    let stays: Vec<&str> = shown["stays"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        stays,
        [
            "global_entries",
            "repository",
            "scan_folder",
            "learned",
            "usage_history",
            "audit_history",
            "backups"
        ]
    );

    // A former owner's: given away, only the workspace names it.
    exec(&w.pool, &format!("UPDATE notifications SET user_id = '{BOB}', metadata = '{{}}' WHERE workspace_id = '{}'", GOES.ws())).await;
    let done = w.delete_now().await;
    assert_eq!(
        (&done["state"], &done["left"]),
        (&json!("done"), &json!([]))
    );
    w.restart();
    super::sweep(&w.state).await;
    let after = all_rows(&w.pool).await;
    let mine = |row: &String| row.contains(GOES.mark);
    for (table, rows) in &before {
        if table == "kv_store" {
            continue;
        }
        let (left, others): (Vec<&String>, Vec<&String>) =
            after[table].iter().partition(|r| mine(r));
        let new = if table == "audit_log" {
            0
        } else {
            others.len()
        };
        let kept: Vec<&String> = rows.iter().filter(|r| !mine(r)).collect();
        if new > 0 || !kept.is_empty() {
            assert_eq!(
                others.iter().filter(|r| rows.contains(**r)).count(),
                kept.len(),
                "{table} lost or changed a row of somebody else"
            );
        }
        if !matches!(
            table.as_str(),
            "audit_log" | "cost_log" | "cleanup_audit_log" | "workspace_deletions"
                // The deleted chat's id and level.
                | "deleted_session_levels"
        ) {
            assert!(
                left.iter()
                    .all(|r| table == "group_channels" && r.contains("\"workspace_id\": null")),
                "{table}: {left:?}"
            );
            if table != "group_channels" {
                assert!(left.is_empty(), "{table}: {left:?}");
            }
        }
    }
    let audit = &after["audit_log"];
    assert!(
        audit
            .iter()
            .any(|r| mine(r) && r.contains("\"toolId\": \"x\""))
    );
    assert!(
        !audit
            .iter()
            .any(|r| mine(r) && r.contains("a secret of the chat")),
        "{audit:?}"
    );
    assert_eq!(
        w.texts(
            "SELECT details->'agreed'->>'notes' FROM audit_log WHERE action = 'workspace_deleted'"
        )
        .await,
        ["1"]
    );
    assert_eq!(
        w.texts("SELECT name || files_dir || work::text || state FROM workspace_deletions")
            .await,
        ["{}done"]
    );
    w.end().await;
}

/// Rows elsewhere that name something that goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_others_have_is_detached_and_does_not_change_its_meaning() {
    let w = World::new().await;
    fill(&w.pool, &[GOES, HOME, NONE]).await;
    let (gone, home, none) = (GOES, HOME, NONE);
    exec(&w.pool, &format!(
        "UPDATE memories SET superseded_by = '{}' WHERE id = '{}';
         UPDATE knowledge_links SET to_id = '{}' WHERE id IN ('{}', '{}');
         INSERT INTO case_links (case_id, entity_type, entity_id) VALUES ('{}', 'note', '{}');
         DELETE FROM hook_executions;
         INSERT INTO hook_executions (source, status, result) VALUES ('hook', 'success', '{{\"agentId\":\"{agent}\"}}'), ('hook', 'success', '{{\"agentId\":\"other\"}}');
         UPDATE records SET type_id = '{rtype}' WHERE id = '{relse}';
         INSERT INTO audit_log (user_id, action, resource_type, resource_id, details) SELECT '{ALICE}', 'settings_changed', 'x', id, '{{\"name\":\"a name\"}}'
           FROM unnest(ARRAY['{sec}', '{tl}', '{sf}']) id;
         UPDATE hooks SET session_id = '{}', is_enabled = true WHERE id = '{}';
         INSERT INTO hooks (id, user_id, name, trigger, trigger_config, action, action_config, is_enabled) VALUES
           ('{}', '{ALICE}', 'Asked', 'agent_completed', '{{\"proposal\":{{\"sessionId\":\"{}\"}}}}', 'notify', '{{}}', false);
         UPDATE workspace_project_repos SET root_path = '/srv/{}' WHERE workspace_id = '{}';
         INSERT INTO embeddings (id, source_id, content, model, embedding, purpose, content_sha256, embedding_version, user_id, workspace_id, repo_id)
           VALUES ('{}', 'repo:x', 'map', 'm', '[0.5]', 'repo', 'x', 'v', '{ALICE}', '{}', '{}');",
        gone.id("memories"), none.id("memories"),
        gone.id("notes"), none.id("knowledge_links"), home.id("knowledge_links"),
        home.id("cases"), gone.id("notes"),
        gone.id("sessions"), none.id("hooks"),
        none.id("proposal"), gone.id("sessions"),
        gone.mark, home.ws(),
        home.id("moved"), gone.ws(), gone.id("workspace_repos"),
        agent = gone.id("agents"), rtype = gone.id("record_types"), relse = home.id("records"),
        sec = gone.id("vault"), tl = gone.id("task_lists"), sf = gone.id("scan_folders"))).await;
    let shown = w.preview().await;
    let stays = shown["stays"].as_array().unwrap();
    assert!(
        stays.contains(&json!({ "kind": "global_schedule", "count": 1 })),
        "{shown}"
    );
    let count = |kind: &str| {
        shown["counts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == kind)
            .map(|c| c["count"].clone())
    };
    assert_eq!(
        count("schedules"),
        Some(json!(2)),
        "its own and the proposal"
    );
    assert_eq!(count("repositories"), None, "it moves");
    assert_eq!(
        (count("records"), count("recordsElsewhere")),
        (Some(json!(1)), Some(json!(1)))
    );
    w.delete_now().await;

    assert_eq!(
        w.texts(&format!(
            "SELECT (valid_until IS NOT NULL)::text FROM memories WHERE id = '{}'",
            none.id("memories")
        ))
        .await,
        ["true"]
    );
    assert_eq!(
        w.texts("SELECT concat(to_id, to_type) FROM knowledge_links ORDER BY id")
            .await,
        ["", ""]
    );
    assert_eq!(
        w.texts("SELECT entity_id::text FROM case_links ORDER BY 1")
            .await
            .iter()
            .filter(|e| e.starts_with(gone.mark))
            .count(),
        0
    );
    assert_eq!(
        w.texts(&format!(
            "SELECT concat(session_id, is_enabled) FROM hooks WHERE id = '{}'",
            none.id("hooks")
        ))
        .await,
        ["t"]
    );
    assert_eq!(
        w.texts("SELECT result->>'agentId' FROM hook_executions")
            .await,
        ["other"]
    );
    assert!(
        w.texts("SELECT details::text FROM audit_log WHERE details ? 'name'")
            .await
            .is_empty()
    );
    assert!(
        w.texts("SELECT name FROM hooks WHERE name = 'Asked'")
            .await
            .is_empty()
    );
    assert_eq!(
        w.texts(&format!(
            "SELECT workspace_id::text FROM workspace_repos WHERE id = '{}'",
            gone.id("workspace_repos")
        ))
        .await,
        [home.ws()]
    );
    assert_eq!(
        w.texts("SELECT workspace_id::text FROM embeddings WHERE source_id = 'repo:x'")
            .await,
        [home.ws()]
    );
    w.end().await;
}

/// Who may ask, and what has to be in the request, in order. Nothing changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_owner_in_person_and_only_what_was_shown() {
    let w = World::small().await;
    exec(&w.pool, &format!(
        "INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{0}', '{ALICE}', 'owner');
         INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes) VALUES
           ('{ALICE}', 'all', '{}', 'octi_a', '{{}}'), ('{ALICE}', 'write', '{}', 'octi_w', '{{api:write}}'), ('{ALICE}', 'read', '{}', 'octi_r', '{{api:read}}');",
        SPACE.ws(), hash_api_token(ALL_TOKEN), hash_api_token(WRITE_TOKEN), hash_api_token(READ_TOKEN))).await;
    let shown = w.preview().await;
    let agreed = json!({ "digest": shown["digest"], "name": shown["name"] });
    let before = all_rows(&w.pool).await["workspaces"].clone();
    let preview = |s: Scope| format!("{}/deletion", uri(s));
    let code = |r: (StatusCode, Value)| {
        (
            r.0.as_u16(),
            r.1["code"].as_str().unwrap_or_default().to_owned(),
        )
    };
    let coded = |status: u16, c: &str| (status, c.to_owned());

    let (status, _) = w
        .send("DELETE", &uri(GOES), "", HOME, Some(agreed.clone()))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = w.send("GET", &preview(GOES), "", HOME, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for who in [ALL_TOKEN, WRITE_TOKEN, READ_TOKEN, "mcp"] {
        assert_eq!(
            code(
                w.send("DELETE", &uri(GOES), who, HOME, Some(agreed.clone()))
                    .await
            ),
            coded(403, "in_person_required"),
            "{who}"
        );
        assert_eq!(
            code(w.send("GET", &preview(GOES), who, HOME, None).await),
            coded(403, "in_person_required"),
            "{who}"
        );
    }
    for (who, own, target) in [
        ("bob", BOBS, GOES),
        ("alice", HOME, BOBS),
        ("alice", HOME, SPACE),
        ("alice", HOME, NONE),
    ] {
        assert_eq!(
            code(
                w.send("DELETE", &uri(target), who, own, Some(agreed.clone()))
                    .await
            ),
            coded(404, "workspace_not_found"),
            "{who}"
        );
        assert_eq!(
            code(w.send("GET", &preview(target), who, own, None).await),
            coded(404, "workspace_not_found"),
            "{who}"
        );
    }
    assert_eq!(
        code(
            w.send("DELETE", "/api/me/workspaces/x", "alice", HOME, None)
                .await
        ),
        coded(404, "workspace_not_found")
    );
    assert_eq!(
        code(
            w.send("DELETE", &uri(HOME), "alice", HOME, Some(agreed.clone()))
                .await
        ),
        coded(400, "cannot_delete_default")
    );
    assert_eq!(
        code(w.send("GET", &preview(HOME), "alice", HOME, None).await),
        coded(400, "cannot_delete_default")
    );
    for body in [
        None,
        Some(json!({})),
        Some(json!({ "digest": shown["digest"] })),
        Some(json!({ "name": shown["name"] })),
        Some(json!([1])),
    ] {
        assert_eq!(
            code(w.send("DELETE", &uri(GOES), "alice", HOME, body).await),
            coded(400, "confirmation_required")
        );
    }
    let named = |name: &str| Some(json!({ "digest": shown["digest"], "name": name }));
    assert_eq!(
        code(
            w.send("DELETE", &uri(GOES), "alice", HOME, named("work dddddddd"))
                .await
        ),
        coded(400, "name_mismatch")
    );
    let stale = Some(json!({ "digest": "0", "name": shown["name"] }));
    assert_eq!(
        code(w.send("DELETE", &uri(GOES), "alice", HOME, stale).await),
        coded(409, "content_changed")
    );

    // An admin acting as Bob is not Bob.
    exec(&w.pool, &format!(
        "UPDATE workspaces SET is_default = false WHERE id = '{}';
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('{}', '{BOB}', 'new', 'New', 'new', true, 'personal');
         INSERT INTO impersonation_sessions (actor_user_id, target_user_id, actor_session_hash, expires_at)
           VALUES ('{ALICE}', '{BOB}', '{}', now() + interval '1 hour');",
        BOBS.ws(), BOBS.id("new"), octipus_security::crypto::sha256_hex(b"alice"))).await;
    assert_eq!(
        code(
            w.send("DELETE", &uri(BOBS), "alice", BOBS, Some(agreed.clone()))
                .await
        ),
        coded(403, "in_person_required")
    );
    assert_eq!(
        code(w.send("GET", &preview(BOBS), "alice", BOBS, None).await),
        coded(403, "in_person_required")
    );
    exec(&w.pool, "DELETE FROM impersonation_sessions").await;
    let after = &all_rows(&w.pool).await["workspaces"];
    assert!(
        before
            .iter()
            .filter(|r| !r.contains(BOBS.mark))
            .all(|r| after.contains(r))
    );
    assert!(
        w.texts("SELECT state FROM workspace_deletions")
            .await
            .is_empty()
    );

    // Spaces around the name are fine; a repeat is answered, to its owner only.
    let (status, body) = w
        .send(
            "DELETE",
            &uri(GOES),
            "alice",
            HOME,
            named(" Work dddddddd\n"),
        )
        .await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::ACCEPTED, &json!("stopping"))
    );
    assert_eq!(w.settled().await["state"], "done");
    let (status, again) = w
        .send("DELETE", &uri(GOES), "alice", HOME, Some(agreed.clone()))
        .await;
    let done = json!({ "workspaceId": GOES.ws(), "name": "Work dddddddd", "state": "done", "left": [], "failing": false });
    assert_eq!((status, &again), (StatusCode::OK, &done));
    assert_eq!(w.preview().await, done);
    assert_eq!(
        code(
            w.send("DELETE", &uri(GOES), "bob", BOBS, Some(agreed))
                .await
        ),
        coded(404, "workspace_not_found")
    );
    assert_eq!(
        code(w.send("GET", &preview(GOES), "bob", BOBS, None).await),
        coded(404, "workspace_not_found")
    );
    w.end().await;
}

/// The other routes that change a workspace: a token needs `api:write`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_that_may_only_read_changes_no_workspace() {
    let w = World::small().await;
    exec(&w.pool, &format!(
        "INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes) VALUES
           ('{ALICE}', 'read', '{}', 'octi_r', '{{api:read,chat}}'), ('{ALICE}', 'write', '{}', 'octi_w', '{{api:write}}'), ('{ALICE}', 'all', '{}', 'octi_a', '{{}}');",
        hash_api_token(READ_TOKEN), hash_api_token(WRITE_TOKEN), hash_api_token(ALL_TOKEN))).await;
    let calls = |n: usize| {
        [
            (
                "POST",
                "/api/me/workspaces".to_owned(),
                json!({ "slug": format!("s{n}"), "name": "S" }),
            ),
            ("PATCH", uri(GOES), json!({ "name": format!("Name {n}") })),
            ("POST", format!("{}/default", uri(GOES)), json!({})),
            ("POST", format!("{}/default", uri(HOME)), json!({})),
            (
                "POST",
                format!("{}/transfer", uri(GOES)),
                json!({ "recipientUsername": "nobody" }),
            ),
        ]
    };
    let before = all_rows(&w.pool).await["workspaces"].clone();
    for (method, path, body) in calls(0) {
        let (status, body) = w.send(method, &path, READ_TOKEN, HOME, Some(body)).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::FORBIDDEN,
                json!({ "error": "API token missing required scope \"api:write\"" })
            ),
            "{path}"
        );
    }
    assert_eq!(all_rows(&w.pool).await["workspaces"], before);
    for (n, who) in [WRITE_TOKEN, ALL_TOKEN, "alice"].iter().enumerate() {
        for (method, path, body) in calls(n + 1) {
            let (status, body) = w.send(method, &path, who, HOME, Some(body)).await;
            let want = if path.ends_with("transfer") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            assert!(
                status == want || status == StatusCode::CREATED,
                "{who} {path}: {status} {body}"
            );
        }
    }
    w.end().await;
}

/// What was agreed to is what goes: other content asks again, what comes by
/// itself does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_content_asks_again_and_a_message_does_not() {
    let w = World::new().await;
    fill(&w.pool, &[GOES, HOME, NONE]).await;
    let mut last = w.preview().await["digest"].clone();
    let (ws, chat) = (GOES.ws(), GOES.id("sessions"));
    for sql in [
        format!("INSERT INTO messages (session_id, role, content) VALUES ('{chat}', 'user', 'Hi')"),
        format!(
            "UPDATE sessions SET message_count = 9, token_count = 9, updated_at = now() WHERE id = '{chat}'"
        ),
        format!(
            "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, kind) VALUES ('{ALICE}', '{ws}', 'webchat', 'run', 'automation')"
        ),
        format!(
            "INSERT INTO notes (user_id, workspace_id, slug, title, body_sha256) VALUES ('{ALICE}', '{}', 'other', 'Other', '')",
            HOME.ws()
        ),
    ] {
        exec(&w.pool, &sql).await;
        assert_eq!(w.preview().await["digest"], last, "{sql}");
    }
    write(&w.home(GOES).join(".octipus/tool-output/x.txt"));
    assert_eq!(w.preview().await["digest"], last, "Octipus's own files");
    for sql in [
        format!(
            "INSERT INTO notes (user_id, workspace_id, slug, title, body_sha256) VALUES ('{ALICE}', '{ws}', 'n', 'N', '')"
        ),
        "UPDATE notes SET body = 'edited', updated_at = now() WHERE slug = 'n'".to_owned(),
        format!("UPDATE memories SET updated_at = now() WHERE workspace_id = '{ws}'"),
        format!("UPDATE hooks SET updated_at = now() WHERE workspace_id = '{ws}'"),
        format!(
            "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id) VALUES ('{ALICE}', '{ws}', 'webchat', 'new')"
        ),
        format!("UPDATE workspaces SET name = 'Renamed' WHERE id = '{ws}'"),
        format!(
            "UPDATE workspace_projects SET revision = revision + 1 WHERE workspace_id = '{ws}'"
        ),
        format!(
            "INSERT INTO vault (user_id, scope, workspace_id, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag) VALUES ('{ALICE}', 'workspace', '{ws}', 'k', 'api_key', 'x', 'x', 'x')"
        ),
    ] {
        let old = w.preview().await;
        exec(&w.pool, &sql).await;
        let (status, body) = w.delete(&old).await;
        if sql.contains("SET name") {
            assert_eq!(
                (status, &body["code"]),
                (StatusCode::BAD_REQUEST, &json!("name_mismatch"))
            );
        } else {
            assert_eq!(
                (status, &body["code"]),
                (StatusCode::CONFLICT, &json!("content_changed")),
                "{sql}"
            );
            assert_eq!(
                body["preview"],
                w.preview().await,
                "the answer shows what it is now"
            );
        }
        let now = w.preview().await["digest"].clone();
        assert_ne!(now, last, "{sql}");
        last = now;
    }
    write(&w.home(GOES).join("files/new.txt"));
    let shown = w.preview().await;
    assert_ne!(shown["digest"], last, "a new file");
    assert_eq!(
        shown["files"],
        json!({ "count": 2, "bytes": 8, "complete": true })
    );
    std::fs::write(w.home(GOES).join("files/new.txt"), "longer").unwrap();
    assert_ne!(
        w.preview().await["digest"],
        shown["digest"],
        "an edited file"
    );
    w.end().await;
}

/// Folders and files: what is Octipus's own for this workspace goes, what is
/// the user's or used elsewhere stays, and no link is followed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn its_files_go_and_no_link_is_followed() {
    let w = World::new().await;
    fill(&w.pool, &[GOES, HOME, NONE, BOBS]).await;
    let (home, repo) = (w.home(GOES), w.at("repo"));
    let chat = GOES.id("sessions");
    let (branched, shared_upload) = (GOES.id("upload"), GOES.id("shared"));
    let (voice, found) = (GOES.id("voice"), GOES.id("found"));
    write(&home.join("files/a.txt"));
    write(&home.join("files/shared-repo/src.rs"));
    write(&w.home(HOME).join("files/a.txt"));
    std::os::unix::fs::symlink(&repo, home.join("files/link")).unwrap();
    write(&home.join("files/clone/.git/HEAD"));
    write(&home.join("files/clone/unpushed.rs"));
    write(&home.join("files/monorepo/.git/HEAD"));
    write(&home.join("files/monorepo/top.rs"));
    write(&home.join("files/listed/work.rs"));
    write(&repo.join(".octipus/media/generated/mine.png"));
    write(&repo.join(".octipus/media/generated/other.png"));
    write(&repo.join(".octipus/tool-output/mcp_mine.txt"));
    for name in [
        &chat,
        &branched,
        &shared_upload,
        &voice,
        &found,
        &HOME.id("sessions"),
    ] {
        write(&repo.join(format!(".octipus/attachments/{name}/a.png")));
    }
    write(&repo.join("code.rs"));
    write(&repo.join(".octipus/tool-output/call_mine.txt"));
    write(&repo.join(".octipus/tool-output/call_other.txt"));
    let documents = w.at(&format!("documents/users/{ALICE}/workspaces/{}", GOES.ws()));
    write(&documents.join("uncategorized/d.pdf"));
    write(&w.at("documents/old/d.pdf"));
    write(&w.at("documents/old/both.pdf"));
    write(&w.at("elsewhere/d.pdf"));
    write(&w.at(&format!("bundles/{}/index.html", GOES.id("artifacts"))));
    write(&w.at(&format!("bundles/{}/index.html", HOME.id("artifacts"))));
    // Two days of trajectories, one compressed, with records of both chats.
    let record = |s: &str| {
        format!("{{\"schemaVersion\":1,\"rootSessionId\":\"{s}\",\"userMessage\":\"of {s}\"}}\n")
    };
    let day = [
        record(&HOME.id("sessions")),
        record(&chat),
        record(&HOME.id("sessions")),
    ]
    .concat();
    let (plain, packed) = (w.at("2026-12-01.jsonl"), w.at("2026-12-02.jsonl"));
    std::fs::write(&plain, &day).unwrap();
    let gz = w.at("2026-12-02.jsonl.gz");
    let mut enc = flate2::write::GzEncoder::new(
        std::fs::File::create(&gz).unwrap(),
        flate2::Compression::default(),
    );
    enc.write_all(day.as_bytes()).unwrap();
    enc.finish().unwrap();
    let run = |id: &str, path: &Path| {
        format!(
        "INSERT INTO trajectory_runs (user_id, workspace_id, root_session_id, outcome, started_at, ended_at, jsonl_path, jsonl_line)
         VALUES ('{ALICE}', '{}', '{id}', 'success', now(), now(), '{}', 2);", GOES.ws(), path.display())
    };
    exec(&w.pool, &format!(
        "{}{}
         UPDATE sessions SET context = jsonb_build_object('projectPath', '{repo}') WHERE id = '{chat}';
         UPDATE workspace_project_repos SET root_path = '{home}/files/shared-repo' WHERE workspace_id = '{other}';
         UPDATE workspace_project_repos SET root_path = '{home}/files/listed' WHERE workspace_id = '{ws}';
         UPDATE sessions SET context = jsonb_build_object('projectPath', '{home}/files/monorepo/api') WHERE id = '{bobs}';
         INSERT INTO messages (session_id, role, content) VALUES
           ('{chat}', 'tool', E'x\n\n[... 9 of 60000 characters omitted. The FULL output is saved at {repo}/.octipus/tool-output/call_mine.txt — read or grep that file instead of re-running the command ...]'),
           ('{chat}', 'tool', '{{\"hint\":\"\",\"spillPath\":\"{repo}/.octipus/tool-output/mcp_mine.txt\",\"truncated\":true}}'),
           ('{chat}', 'tool', 'M .octipus/tool-output/call_other.txt .octipus/attachments/{found}/a.png ../../../etc'),
           ('{bobs}', 'user', 'See .octipus/attachments/{shared_upload}/a.png.');
         INSERT INTO messages (session_id, role, content, metadata) VALUES
           ('{chat}', 'user', 'See', '{{\"attachments\":[{{\"path\":\".octipus/attachments/{branched}/a.png\"}},{{\"path\":\".octipus/attachments/{shared_upload}/a.png\"}}]}}'),
           ('{chat}', 'user', '[Voice note kept at .octipus/attachments/{voice}/v.ogg]', '{{}}'),
           ('{chat}', 'assistant', 'Here', '{{\"attachments\":[{{\"path\":\"{repo}/.octipus/media/generated/mine.png\"}}]}}');
         UPDATE documents SET storage_path = '{root}/documents/old/d.pdf' WHERE id = '{d}';
         INSERT INTO documents (user_id, workspace_id, filename, original_name, mime_type, size, storage_path) VALUES
           ('{ALICE}', '{ws}', 'x', 'x', 'x', 1, '{root}/elsewhere/d.pdf'),
           ('{ALICE}', '{ws}', 'x', 'x', 'x', 1, '{root}/documents/old/both.pdf'),
           ('{ALICE}', NULL, 'x', 'x', 'x', 1, '{root}/documents/old/both.pdf');",
        run(&chat, &plain), run(&chat, &packed),
        repo = repo.display(), home = home.display(), other = HOME.ws(), bobs = BOBS.id("sessions"),
        root = w.at("").display().to_string().trim_end_matches('/'), d = GOES.id("documents"), ws = GOES.ws())).await;
    let shown = w.preview().await;
    let staying: Vec<&Value> = shown["stays"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| {
            s["kind"] == "repository"
                && s["label"]
                    .as_str()
                    .unwrap()
                    .starts_with(home.to_str().unwrap())
        })
        .map(|s| &s["label"])
        .collect();
    assert_eq!(
        staying,
        ["clone", "listed", "monorepo", "shared-repo"]
            .map(|n| json!(home.join("files").join(n)))
            .iter()
            .collect::<Vec<_>>(),
        "each once and whole: {shown}"
    );
    assert_eq!(w.delete_now().await["state"], "done");

    assert!(!home.join("files/a.txt").exists() && !home.join("files/link").exists());
    assert!(
        home.join("files/shared-repo/src.rs").exists(),
        "another workspace's project works in it"
    );
    for kept in [
        "clone/.git/HEAD",
        "clone/unpushed.rs",
        "monorepo/top.rs",
        "listed/work.rs",
    ] {
        assert!(home.join("files").join(kept).exists(), "{kept}");
    }
    assert!(w.home(HOME).join("files/a.txt").exists());
    let kept = |p: &str| repo.join(p).exists();
    assert!(kept("code.rs"));
    assert!(
        !kept(&format!(".octipus/attachments/{chat}"))
            && !kept(&format!(".octipus/attachments/{branched}"))
            && !kept(&format!(".octipus/attachments/{voice}"))
    );
    assert!(
        kept(&format!(".octipus/attachments/{found}")),
        "a name in the output of a command is not its file"
    );
    assert!(
        !kept(".octipus/media/generated/mine.png") && kept(".octipus/media/generated/other.png")
    );
    assert!(!kept(".octipus/tool-output/mcp_mine.txt"));
    assert!(
        kept(&format!(".octipus/attachments/{shared_upload}")),
        "a chat of somebody else shows it"
    );
    assert!(kept(&format!(
        ".octipus/attachments/{}",
        HOME.id("sessions")
    )));
    assert!(
        !kept(".octipus/tool-output/call_mine.txt") && kept(".octipus/tool-output/call_other.txt")
    );
    assert!(!documents.exists() && !w.at("documents/old/d.pdf").exists());
    assert!(w.at("documents/old/both.pdf").exists() && w.at("elsewhere/d.pdf").exists());
    assert!(!w.at(&format!("bundles/{}", GOES.id("artifacts"))).exists());
    assert!(w.at(&format!("bundles/{}", HOME.id("artifacts"))).exists());
    let want = [
        record(&HOME.id("sessions")),
        "{}\n".to_owned(),
        record(&HOME.id("sessions")),
    ]
    .concat();
    assert_eq!(std::fs::read_to_string(&plain).unwrap(), want);
    let mut text = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&gz).unwrap())
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, want);
    w.end().await;
}

/// Work that does not stop leaves the workspace as it was; the queue and what
/// waits for its owner are stopped all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_that_does_not_stop_keeps_the_workspace() {
    let w = World::small().await;
    let ws = GOES.ws();
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{0}', '{ALICE}', '{ws}', 'webchat', 'c');
         INSERT INTO background_jobs (kind, status, user_id, workspace_id, title) VALUES
           ('learning', 'queued', '{ALICE}', '{ws}', 'queued'), ('document', 'running', '{ALICE}', '{ws}', 'reading');
         INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status) VALUES
           ('{1}', 'a', '{0}', '{ALICE}', '{ws}', 'P', 'custom', 'awaiting_approval');
         INSERT INTO agents (id, session_id, user_id, workspace_id, status) VALUES ('stuck', '{0}', '{ALICE}', '{ws}', 'running');",
        GOES.id("sessions"), GOES.id("pipelines"))).await;
    let shown = w.preview().await;
    assert_eq!(
        shown["running"],
        json!({ "chats": 0, "agents": 1, "pipelines": 1, "jobs": 2, "scans": 0, "companion": false })
    );
    let row = w
        .texts("SELECT to_jsonb(w)::text FROM workspaces w WHERE kind = 'personal' ORDER BY id")
        .await;
    let (status, body) = w.delete(&shown).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // The same request again, as a proxy or a second tab sends it, says how
    // far it is and changes nothing.
    let (status, again) = w.delete(&shown).await;
    assert_eq!((status, &again), (StatusCode::ACCEPTED, &body));
    assert_eq!(again["state"], "stopping");
    // Nobody else takes it back while this process works on it.
    super::sweep(&w.state).await;
    assert_eq!(w.preview().await["state"], "stopping");
    let after = w.settled().await;
    assert_eq!(after["running"]["agents"], 1, "the preview again: {after}");
    assert_eq!(
        w.texts("SELECT to_jsonb(w)::text FROM workspaces w WHERE kind = 'personal' ORDER BY id")
            .await,
        row
    );
    assert!(
        w.texts("SELECT state FROM workspace_deletions")
            .await
            .is_empty()
    );
    assert_eq!(
        w.texts("SELECT status::text FROM pipelines").await,
        ["stopped"]
    );
    assert_eq!(
        w.texts("SELECT status FROM background_jobs ORDER BY title")
            .await,
        ["cancelled", "running"]
    );
    // It can be used again, and deleted once the work has ended.
    let (status, _) = w
        .send(
            "PATCH",
            &uri(GOES),
            "alice",
            GOES,
            Some(json!({ "name": "Still here" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    exec(&w.pool, "UPDATE agents SET status = 'stopped'").await;
    assert_eq!(w.delete_now().await["state"], "done");
    w.end().await;
}

/// While it is being deleted the workspace is nowhere, and nothing is
/// scheduled in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_that_is_being_deleted_is_not_found() {
    let w = World::small().await;
    marked(&w, "stopping").await;
    let (status, body) = w
        .send("GET", "/api/me/workspaces/overview", "alice", HOME, None)
        .await;
    assert!(
        status != StatusCode::OK || !body.to_string().contains(GOES.mark),
        "{body}"
    );
    let list = crate::routes::workspaces::list(
        axum::extract::State(Arc::clone(&w.state)),
        axum::Extension(alice()),
    )
    .await
    .unwrap();
    assert!(
        !list.body()["workspaces"].to_string().contains(GOES.mark),
        "{:?}",
        list.body()
    );
    for (method, path, body) in [
        ("PATCH", uri(GOES), json!({ "name": "X" })),
        ("POST", format!("{}/default", uri(GOES)), json!({})),
        (
            "POST",
            format!("{}/transfer", uri(GOES)),
            json!({ "recipientUsername": "bob" }),
        ),
    ] {
        let (status, body) = w.send(method, &path, "alice", HOME, Some(body)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }
    let (status, _) = w
        .send(
            "PATCH",
            &uri(HOME),
            "alice",
            GOES,
            Some(json!({ "name": "X" })),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "it is no workspace to work in");
    assert!(super::gone(&w.pool, Some(&GOES.ws()), "").await.unwrap());
    assert!(
        super::gone(&w.pool, None, &GOES.id("sessions"))
            .await
            .unwrap()
    );
    assert!(
        !super::gone(&w.pool, Some(&HOME.ws()), &HOME.id("sessions"))
            .await
            .unwrap()
    );
    // Its owner is told why it is refused; nobody else.
    let refused = async |who: &str, method: &str| {
        let (_, body) = w.send(method, "/api/notes", who, GOES, None).await;
        (body["code"].clone(), body["deletion"].clone())
    };
    let denied = json!("workspace_denied");
    assert_eq!(
        refused("alice", "GET").await,
        (denied.clone(), json!("deleting"))
    );
    assert_eq!(refused("bob", "GET").await, (denied.clone(), Value::Null));
    // The state is answered whichever workspace the request names.
    let (status, body) = w
        .send(
            "GET",
            &format!("{}/deletion", uri(GOES)),
            "alice",
            GOES,
            None,
        )
        .await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::OK, &json!("stopping"))
    );
    exec(
        &w.pool,
        "UPDATE workspace_deletions SET state = 'purging', last_error = 'secret detail'",
    )
    .await;
    let body = w.preview().await;
    assert_eq!(
        (&body["state"], &body["left"]),
        (&json!("deleting"), &json!([]))
    );
    assert_eq!(refused("alice", "GET").await.1, "deleting");
    exec(
        &w.pool,
        "UPDATE workspace_deletions SET state = 'files', last_error = E'/a\n/b'",
    )
    .await;
    assert_eq!(refused("alice", "GET").await.1, "deleted");
    let entry = json!({ "workspaceId": GOES.ws(), "name": "Work", "state": "cleaning", "left": ["/a", "/b"], "failing": false });
    assert_eq!(w.preview().await, entry);
    let (_, list) = w
        .send("GET", "/api/me/workspaces", "alice", GOES, None)
        .await;
    assert_eq!(list["deletions"], json!([entry]));
    let (_, list) = w.send("GET", "/api/me/workspaces", "bob", BOBS, None).await;
    assert_eq!(list.get("deletions"), None);
    w.end().await;
}

fn alice() -> crate::pipeline::Principal {
    crate::pipeline::Principal {
        user: Some(crate::pipeline::User {
            id: ALICE.into(),
            username: "alice".into(),
            is_admin: true,
            scopes: vec![],
            credential: crate::pipeline::Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: Some(crate::pipeline::Workspace::Personal { id: HOME.ws() }),
    }
}

/// The workspace as a server left it that ended in `state`.
async fn marked(w: &World, state: &str) {
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{}', '{ALICE}', '{1}', 'webchat', 'c');
         UPDATE workspaces SET kind = 'deleting' WHERE id = '{1}';
         INSERT INTO workspace_deletions (workspace_id, user_id, name, files_dir, digest, state) VALUES ('{1}', '{ALICE}', 'Work', '{1}', 'x', '{state}');",
        GOES.id("sessions"), GOES.ws())).await;
    write(&w.home(GOES).join("files/a.txt"));
}

/// A server that ends in the middle: the next one finishes what cannot be
/// taken back, and takes back what can.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_finishes_or_takes_it_back() {
    let mut w = World::small().await;
    marked(&w, "stopping").await;
    // A row that cannot be swept does not stop the next.
    exec(&w.pool, &format!(
        "INSERT INTO workspace_deletions (workspace_id, user_id, name, files_dir, digest, state, work, created_at)
         VALUES ('{}', '{ALICE}', 'Broken', 'x', 'x', 'files', '[1]', now() - interval '1 day')", NONE.ws())).await;
    w.restart();
    super::sweep(&w.state).await;
    let shown = w.preview().await;
    assert_eq!(
        shown["counts"],
        json!([{ "kind": "chats", "count": 1 }]),
        "{shown}"
    );
    assert!(w.home(GOES).join("files/a.txt").exists());
    assert!(
        !super::undo(&w.pool, &GOES.ws()).await.unwrap(),
        "only once"
    );
    assert_eq!(
        w.texts("SELECT name FROM workspace_deletions").await,
        ["Broken"]
    );
    w.end().await;

    for state in ["purging"] {
        let mut w = World::small().await;
        marked(&w, state).await;
        // Another server works on it.
        let lease = super::Lease::take(&w.pool, &GOES.ws())
            .await
            .unwrap()
            .unwrap();
        w.restart();
        super::sweep(&w.state).await;
        assert_eq!(w.preview().await["state"], "deleting");
        lease.release().await;
        // The database gives the lock back a moment after its connection ends.
        for _ in 0..100 {
            super::sweep(&w.state).await;
            if w.preview().await["state"] == "done" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            w.texts("SELECT state || attempts FROM workspace_deletions")
                .await,
            ["done0"],
            "{state}"
        );
        assert!(w.texts("SELECT id::text FROM sessions").await.is_empty());
        assert_eq!(
            w.texts("SELECT id::text FROM workspaces ORDER BY 1").await,
            [HOME.ws(), BOBS.ws()]
        );
        assert!(!w.home(GOES).exists());
        w.end().await;
    }
}

/// A file that cannot be removed: deleted, with the rest to come. What a turn
/// wrote late goes too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_cannot_be_removed_is_tried_again() {
    let mut w = World::small().await;
    let chat = GOES.id("sessions");
    let folder = w.at("project");
    let day = w.at("2026-12-01.jsonl");
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context)
         VALUES ('{chat}', '{ALICE}', '{0}', 'webchat', 'c', jsonb_build_object('projectPath', '{1}'));
         INSERT INTO trajectory_runs (user_id, workspace_id, root_session_id, outcome, started_at, ended_at, jsonl_path, jsonl_line)
         VALUES ('{ALICE}', '{0}', '{chat}', 'success', now(), now(), '{2}', 1);
         INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', '{3}', 'json', 'security');",
        GOES.ws(), folder.display(), day.display(),
        json!([{ "id": "mine", "name": "mine", "userId": ALICE, "workspaceId": GOES.ws(), "backend": "host", "enabled": true, "roots": [folder] }]))).await;
    w.restart();
    write(&w.home(GOES).join("files/a.txt"));
    // A file where a project was holds nothing up.
    write(&folder);
    // A folder where a file has to be read does.
    write(&day.join("x"));
    let shown = w.delete_now().await;
    assert_eq!(shown["state"], "cleaning", "{shown}");
    // Which, and not why.
    assert_eq!(shown["left"], json!([day]));
    assert_eq!(shown["failing"], false);
    assert!(!w.home(GOES).exists(), "the rest is gone");
    assert_eq!(
        w.texts("SELECT value::text FROM settings WHERE key = 'security.executionEnvironments'")
            .await,
        ["[]"]
    );
    let error = w
        .texts("SELECT state || attempts || coalesce(last_error, '') FROM workspace_deletions")
        .await;
    assert!(
        error[0].starts_with("files1") && error[0].contains("2026"),
        "{error:?}"
    );
    let agreed = json!({ "digest": "", "name": "" });
    let (status, body) = w.delete(&agreed).await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::ACCEPTED, &json!("cleaning")),
        "a repeat says so too"
    );
    w.restart();
    super::sweep(&w.state).await;
    let attempts = "SELECT attempts::text FROM workspace_deletions";
    assert_eq!(w.texts(attempts).await, ["1"], "not again at once");
    for _ in 0..2 {
        w.sweep_later().await;
    }
    let shown = w.preview().await;
    assert_eq!(
        (&shown["failing"], &shown["left"]),
        (&json!(true), &json!([day]))
    );
    std::fs::remove_dir_all(&day).unwrap();
    std::fs::remove_file(&folder).unwrap();
    // What was done once is not done again.
    write(&folder.join(format!(".octipus/attachments/{chat}/a.png")));
    w.sweep_later().await;
    assert!(folder.join(format!(".octipus/attachments/{chat}")).exists());
    assert_eq!(w.preview().await["failing"], false);
    let (status, body) = w.delete(&agreed).await;
    assert_eq!((status, &body["state"]), (StatusCode::OK, &json!("done")));

    exec(&w.pool, &format!(
        "INSERT INTO tool_actions (id, user_id, session_id, agent_id, tool_id, tool_name, argument_hash, status)
           VALUES (gen_random_uuid(), '{ALICE}', '{chat}', 'a', 't', 't', 'h', 'completed');
         INSERT INTO notifications (user_id, type, title, metadata) VALUES ('{ALICE}', 'done', 'Late', '{{\"sessionId\":\"{chat}\"}}'), ('{ALICE}', 'done', 'Other', '{{}}');")).await;
    write(&w.home(GOES).join("late.txt"));
    super::sweep(&w.state).await;
    assert!(
        w.texts("SELECT id::text FROM tool_actions")
            .await
            .is_empty()
    );
    assert_eq!(w.texts("SELECT title FROM notifications").await, ["Other"]);
    assert!(!w.home(GOES).exists());
    assert_eq!(
        w.texts("SELECT work::text FROM workspace_deletions").await,
        ["{}"]
    );
    exec(
        &w.pool,
        "UPDATE workspace_deletions SET finished_at = now() - interval '31 days'",
    )
    .await;
    super::sweep(&w.state).await;
    assert!(
        w.texts("SELECT state FROM workspace_deletions")
            .await
            .is_empty()
    );
    w.end().await;
}

/// A write that waits for the purge fails: it neither stays nor becomes an
/// entry for everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_during_the_purge_fails() {
    let w = World::small().await;
    marked(&w, "purging").await;
    let mut slow = w.pool.begin().await.unwrap();
    // The purge waits here, with the workspace locked.
    sqlx::query("LOCK TABLE spend_budgets IN SHARE MODE")
        .execute(&mut *slow)
        .await
        .unwrap();
    let state = Arc::clone(&w.state);
    let sweep = tokio::spawn(async move { super::sweep(&state).await });
    for _ in 0..200 {
        let waits: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%spend_budgets%')")
            .fetch_one(&w.pool).await.unwrap();
        if waits {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let pool = w.pool.clone();
    let insert = tokio::spawn(async move {
        sqlx::query("INSERT INTO notes (user_id, workspace_id, slug, title, body_sha256) VALUES ($1::uuid, $2::uuid, 'late', 'Late', '')")
            .bind(ALICE).bind(GOES.ws()).execute(&pool).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!insert.is_finished(), "it waits for the purge");
    slow.commit().await.unwrap();
    sweep.await.unwrap();
    let err = insert.await.unwrap().unwrap_err();
    assert!(
        err.as_database_error().unwrap().is_foreign_key_violation(),
        "{err}"
    );
    assert!(w.texts("SELECT title FROM notes").await.is_empty());
    assert_eq!(
        w.texts("SELECT state FROM workspace_deletions").await,
        ["done"]
    );
    w.end().await;
}

/// The workspace's execution environments leave the settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn its_environments_leave_the_settings() {
    let w = World::small().await;
    let environment = |id: &str, ws: &str| {
        json!({
            "id": id, "name": id, "userId": ALICE, "workspaceId": ws, "backend": "host", "enabled": true, "roots": [w.at("repo")],
        })
    };
    // The same path on another machine is not this one.
    let chat = GOES.id("sessions");
    let far = w.at("far");
    write(&far.join(format!(".octipus/attachments/{chat}/a.png")));
    let mut remote = environment("box", &GOES.ws());
    remote["backend"] = json!("ssh");
    remote["ssh"] = json!({ "host": "box.example", "user": "alice" });
    remote["roots"] = json!([far]);
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context) VALUES
           ('{chat}', '{ALICE}', '{}', 'webchat', 'c', jsonb_build_object('projectPath', '{}'))", GOES.ws(), far.display())).await;
    exec(&w.pool, &format!(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', '{}', 'json', 'security')",
        json!([environment("mine", &GOES.ws()), environment("other", &HOME.ws()), remote]))).await;
    let mut w = w;
    w.restart();
    let shown = w.preview().await;
    assert_eq!(
        shown["counts"],
        json!([{ "kind": "chats", "count": 1 }, { "kind": "environments", "count": 2 }])
    );
    assert!(
        shown["stays"]
            .as_array()
            .unwrap()
            .contains(&json!({ "kind": "remote_files", "label": "box" })),
        "{shown}"
    );
    assert_eq!(w.delete_now().await["state"], "done");
    assert_eq!(w.texts("SELECT jsonb_path_query_array(value::jsonb, '$[*].id')::text FROM settings WHERE key = 'security.executionEnvironments'").await, ["[\"other\"]"]);
    assert!(
        far.join(format!(".octipus/attachments/{chat}/a.png"))
            .exists()
    );
    w.end().await;
}

/// Schedules of the workspace, and those that wake one of its chats, are not
/// started any more. One that was just being started does not go on elsewhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn its_schedules_neither_start_nor_move() {
    let w = World::small().await;
    let (chat, other) = (GOES.id("sessions"), HOME.id("sessions"));
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
           ('{chat}', '{ALICE}', '{0}', 'webchat', 'c'), ('{other}', '{ALICE}', '{1}', 'webchat', 'h');
         INSERT INTO hooks (user_id, workspace_id, session_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         SELECT '{ALICE}', ws::uuid, chat::uuid, name, 'schedule', '{{}}', 'execute_tool', '{{}}', true, now() - interval '1 minute' FROM (VALUES
           ('own', '{0}', NULL), ('wakes its chat', NULL, '{chat}'), ('everywhere', NULL, NULL), ('of another', '{1}', '{other}')) v(name, ws, chat);",
        GOES.ws(), HOME.ws())).await;
    let due = async |w: &World| {
        let mut due = crate::cron::due_hooks(&w.pool, chrono::Utc::now())
            .await
            .unwrap();
        due.sort_by(|a, b| a.name.cmp(&b.name));
        due
    };
    let names =
        |due: &[crate::cron::DueHook]| due.iter().map(|h| h.name.clone()).collect::<Vec<_>>();
    let before = due(&w).await;
    assert_eq!(
        names(&before),
        ["everywhere", "of another", "own", "wakes its chat"]
    );
    exec(
        &w.pool,
        &format!(
            "UPDATE workspaces SET kind = 'deleting' WHERE id = '{}'",
            GOES.ws()
        ),
    )
    .await;
    assert_eq!(names(&due(&w).await), ["everywhere", "of another"]);
    // A run that was already chosen, and one its owner asks for.
    for (hook, runs) in before.iter().zip([true, true, false, false]) {
        for manual_test in [false, true] {
            let fire = crate::schedule_fire::Fire {
                trigger_type: "schedule",
                manual_test,
            };
            let ran = std::cell::Cell::new(false);
            let action = || async {
                ran.set(true);
                crate::schedule_fire::ActionResult {
                    success: true,
                    data: None,
                    error: None,
                }
            };
            let done =
                crate::schedule_fire::run_hook_with(&w.pool, hook, fire, &Value::Null, action)
                    .await
                    .unwrap();
            let done = done.expect("no other gate declines it");
            assert_eq!((ran.get(), done.success), (runs, runs), "{}", hook.name);
        }
    }
    assert_eq!(
        w.texts("SELECT name || execution_count FROM hooks ORDER BY name")
            .await,
        ["everywhere1", "of another1", "own0", "wakes its chat0"],
        "a refused run is handed back"
    );
    exec(
        &w.pool,
        &format!(
            "UPDATE workspaces SET kind = 'personal' WHERE id = '{}'",
            GOES.ws()
        ),
    )
    .await;
    w.delete_now().await;
    assert_eq!(
        names(&due(&w).await),
        ["everywhere", "of another", "wakes its chat"]
    );

    crate::schedule_actions::bind(&w.state);
    let own = before.iter().find(|h| h.name == "own").unwrap();
    let config = json!({ "toolId": "filesystem", "toolAction": "write", "toolParams": { "path": "late.txt", "content": "late" } });
    let action =
        crate::schedule_actions::execute_tool(&w.pool, &config, &Value::Null, chrono::Utc::now());
    let (ran, _) = Box::pin(crate::schedule_actions::scoped(
        &w.pool, own, "schedule", action,
    ))
    .await;
    assert!(
        ran.error
            .as_deref()
            .is_some_and(|e| e.contains("was deleted before its run started")),
        "{:?}",
        ran.error
    );
    let root = w.at("data").display().to_string();
    let folder = crate::agent_host::workspace_root(&w.pool, &root, ALICE, Some(&GOES.ws())).await;
    assert!(
        folder.starts_with(w.home(GOES)),
        "not the default workspace's: {}",
        folder.display()
    );
    w.end().await;
}

/// The folder `default` is also that of work without a workspace: it stays,
/// also when a former default workspace goes, without the files of its chats.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_folder_of_a_former_default_workspace_stays() {
    let mut w = World::small().await;
    let chat = GOES.id("sessions");
    exec(&w.pool, &format!(
        "UPDATE workspaces SET files_dir = 'default' WHERE id = '{0}';
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{chat}', '{ALICE}', '{0}', 'webchat', 'c');",
        GOES.ws())).await;
    let home = w.home(GOES).with_file_name("default");
    write(&home.join("files/of-everything.txt"));
    write(&home.join(format!("files/.octipus/attachments/{chat}/a.png")));
    let shown = w.preview().await;
    assert_eq!(shown["files"]["count"], 0);
    assert!(
        shown["stays"]
            .as_array()
            .unwrap()
            .contains(&json!({ "kind": "shared_folder", "label": home })),
        "{shown}"
    );
    assert_eq!(w.delete_now().await["state"], "done");
    w.restart();
    super::sweep(&w.state).await;
    assert_eq!(
        w.texts("SELECT work::text FROM workspace_deletions").await,
        ["{}"]
    );
    assert!(home.join("files/of-everything.txt").exists());
    assert!(
        !home
            .join(format!("files/.octipus/attachments/{chat}"))
            .exists()
    );
    w.end().await;
}

/// A later try leaves alone what somebody began to use in the meantime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_try_does_not_take_what_others_use_by_then() {
    let mut w = World::small().await;
    write(&w.home(GOES).join("files/a.txt"));
    assert_eq!(w.delete_now().await["state"], "done");
    write(&w.home(GOES).join("files/late.txt"));
    write(&w.home(GOES).join("files/taken/b.txt"));
    exec(
        &w.pool,
        &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context) VALUES
           ('{}', '{ALICE}', '{}', 'webchat', 'h', jsonb_build_object('projectPath', '{}'))",
        HOME.id("sessions"), HOME.ws(), w.home(GOES).join("files/taken").display()),
    )
    .await;
    w.restart();
    let log = Arc::new(std::fs::File::create(w.at("log")).unwrap());
    let log = tracing_subscriber::fmt().with_ansi(false).with_writer(log);
    super::sweep(&w.state).with_subscriber(log.finish()).await;
    assert!(!w.home(GOES).join("files/late.txt").exists());
    let taken = w.home(GOES).join("files/taken");
    assert!(taken.join("b.txt").exists());
    let log = std::fs::read_to_string(w.at("log")).unwrap();
    assert!(
        log.lines()
            .any(|l| l.contains("it stays") && l.contains(taken.to_str().unwrap())),
        "{log}"
    );
    let shown = w.preview().await;
    assert_eq!(
        (
            &shown["state"],
            &shown["name"],
            &shown["left"],
            &shown["failing"]
        ),
        (
            &json!("done"),
            &json!("Work dddddddd"),
            &json!([format!("{} (something else uses it now)", taken.display())]),
            &json!(false)
        ),
        "{shown}"
    );
    w.end().await;
}

/// What the pass for late files cannot remove is said, and tried again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_file_that_cannot_be_removed_is_told() {
    let w = World::small().await;
    write(&w.home(GOES).join("files/a.txt"));
    assert_eq!(w.delete_now().await["state"], "done");
    // It cannot be looked at: a link in a circle on the way.
    let user = w.home(GOES).parent().unwrap().to_owned();
    std::fs::rename(&user, w.at("workspaces")).unwrap();
    std::os::unix::fs::symlink(&user, &user).unwrap();
    super::sweep(&w.state).await;
    let shown = w.preview().await;
    assert_eq!(
        (&shown["state"], &shown["name"], &shown["left"]),
        (
            &json!("cleaning"),
            &json!("Work dddddddd"),
            &json!([w.home(GOES)])
        ),
        "{shown}"
    );
    std::fs::remove_file(&user).unwrap();
    std::fs::rename(w.at("workspaces"), &user).unwrap();
    write(&w.home(GOES).join("late.txt"));
    w.sweep_later().await;
    assert!(!w.home(GOES).exists());
    super::sweep(&w.state).await;
    assert_eq!(
        w.texts("SELECT state || attempts || name || work::text FROM workspace_deletions")
            .await,
        ["done0{}"]
    );
    w.end().await;
}

/// The days until files are given up count from when they began to go, not
/// from the agreement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_files_have_their_own_days() {
    let mut w = World::small().await;
    marked(&w, "purging").await;
    let day = w.at("2026-12-01.jsonl");
    write(&day.join("x"));
    exec(&w.pool, &format!(
        "UPDATE workspace_deletions SET created_at = now() - interval '30 days', attempts = 12;
         INSERT INTO trajectory_runs (user_id, workspace_id, root_session_id, outcome, started_at, ended_at, jsonl_path, jsonl_line)
           VALUES ('{ALICE}', '{0}', '{1}', 'success', now(), now(), '{2}', 1);",
        GOES.ws(), GOES.id("sessions"), day.display())).await;
    w.restart();
    super::sweep(&w.state).await;
    let shown = w.preview().await;
    assert_eq!(
        (&shown["state"], &shown["left"], &shown["failing"]),
        (&json!("cleaning"), &json!([day]), &json!(false)),
        "{shown}"
    );
    w.end().await;
}

/// More than is named is counted.
#[test]
fn what_is_left_is_named_up_to_a_number() {
    let left: Vec<PathBuf> = (0..23).map(|i| format!("/f/{i}").into()).collect();
    let lines = super::lines(&left, &[]);
    assert_eq!(lines.lines().count(), 21);
    assert!(lines.ends_with("/f/19\nand 3 more, named in the server log"));
    assert_eq!(super::lines(&left[..1], &[]), "/f/0");
    // Those that something else uses have their own number.
    let both = super::lines(&left, &left[..22]);
    assert_eq!(both.lines().count(), 42);
    assert!(
        both.contains("and 3 more, named in the server log\n/f/0 (something else uses it now)\n")
    );
    assert!(both.ends_with("and 2 more (something else uses it now), named in the server log"));
}

/// What stays where the deletion does not go is said before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_it_does_not_reach_is_told() {
    let w = World::small().await;
    // An admin moved the workspace to another disk, and later the documents.
    let home = w.home(GOES);
    write(&w.at("disk/files/a.txt"));
    let upload = w
        .at("disk/files/.octipus/attachments")
        .join(GOES.id("sessions"));
    write(&upload.join("a.png"));
    std::fs::create_dir_all(home.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(w.at("disk"), &home).unwrap();
    for name in ["a.pdf", "b.pdf"] {
        write(&w.at("old").join(name));
    }
    write(&w.at("documents/c.pdf"));
    let project = w.at("project");
    std::fs::create_dir(&project).unwrap();
    let chat = GOES.id("sessions");
    exec(&w.pool, &format!(
        "INSERT INTO documents (user_id, workspace_id, filename, original_name, mime_type, size, storage_path)
           SELECT '{ALICE}', '{0}', 'x', 'x', 'x', 1, '{1}' || p FROM (VALUES ('old/a.pdf'), ('old/b.pdf'), ('documents/c.pdf')) v(p);
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context)
           VALUES ('{chat}', '{ALICE}', '{0}', 'webchat', 'c', jsonb_build_object('projectPath', '{2}'));",
        GOES.ws(), w.at("").display(), project.display())).await;
    let shown = w.preview().await;
    let stays = shown["stays"].as_array().unwrap();
    for told in [
        json!({ "kind": "linked_folder", "label": w.at("disk") }),
        json!({ "kind": "documents_elsewhere", "label": w.at("old"), "count": 2 }),
    ] {
        assert!(stays.contains(&told), "{told}: {shown}");
    }
    assert_eq!(
        (&shown["files"]["complete"], &shown["files"]["count"]),
        (&json!(true), &json!(0)),
        "{shown}"
    );
    // Nobody can look at what Octipus kept in this project.
    std::fs::remove_dir(&project).unwrap();
    std::os::unix::fs::symlink(&project, &project).unwrap();
    assert_eq!(w.preview().await["files"]["complete"], false);
    std::fs::remove_file(&project).unwrap();
    std::fs::rename(w.at("data"), w.at("away")).unwrap();
    assert_eq!(
        w.preview().await["files"]["complete"],
        false,
        "the data folder is not there"
    );
    std::fs::rename(w.at("away"), w.at("data")).unwrap();
    assert_eq!(w.delete_now().await["state"], "done");
    assert!(!home.is_symlink() && w.at("disk/files/a.txt").exists());
    assert!(upload.join("a.png").exists(), "nothing behind the link");
    assert!(w.at("old/a.pdf").exists() && !w.at("documents/c.pdf").exists());
    w.end().await;
}

/// Outside the workspace's folder too, what a chat of another workspace works
/// in stays, by whatever name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_in_an_upload_that_others_work_in_stays() {
    let w = World::small().await;
    let chat = GOES.id("sessions");
    let project = w.at("project");
    let upload = project.join(format!(".octipus/attachments/{chat}"));
    write(&upload.join("unpacked/work.rs"));
    write(&upload.join("a.png"));
    let third = w.home(GOES).join("files/third");
    write(&third.join("work.rs"));
    write(&w.home(GOES).join("files/a.txt"));
    std::os::unix::fs::symlink(&third, w.at("shortcut")).unwrap();
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context) VALUES
           ('{chat}', '{ALICE}', '{0}', 'webchat', 'c', jsonb_build_object('projectPath', '{1}')),
           ('{2}', '{ALICE}', '{3}', 'webchat', 'h', jsonb_build_object('projectPath', '{4}')),
           ('{5}', '{ALICE}', '{3}', 'webchat', 's', jsonb_build_object('projectPath', '{6}'));",
        GOES.ws(), project.display(), HOME.id("sessions"), HOME.ws(), upload.join("unpacked").display(),
        HOME.id("second"), w.at("shortcut").display())).await;
    let shown = w.preview().await;
    for path in [upload.join("unpacked"), third.clone()] {
        let told = json!({ "kind": "repository", "label": path });
        assert!(
            shown["stays"].as_array().unwrap().contains(&told),
            "{told}: {shown}"
        );
    }
    let shown = w.delete_now().await;
    assert_eq!(
        (&shown["state"], &shown["left"]),
        (&json!("done"), &json!([])),
        "its owner was told what stays: {shown}"
    );
    assert!(upload.join("unpacked/work.rs").exists() && !upload.join("a.png").exists());
    assert!(third.join("work.rs").exists() && !w.home(GOES).join("files/a.txt").exists());
    w.end().await;
}

/// Nothing behind a link goes, so what others have there is not told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_others_have_behind_a_link_is_not_named() {
    let mut w = World::small().await;
    let (home, theirs) = (w.home(GOES), w.at("disk/files/theirs"));
    write(&theirs.join("work.rs"));
    std::fs::create_dir_all(home.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(w.at("disk"), &home).unwrap();
    let chat = format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context)
           VALUES ('{}', '{BOB}', '{}', 'webchat', 'b', jsonb_build_object('projectPath', '{}'))",
        BOBS.id("sessions"),
        BOBS.ws(),
        theirs.display()
    );
    exec(&w.pool, &chat).await;
    let shown = w.preview().await;
    assert!(!shown.to_string().contains("theirs"), "{shown}");
    assert!(
        shown["stays"]
            .as_array()
            .unwrap()
            .contains(&json!({ "kind": "linked_folder", "label": w.at("disk") }))
    );
    // Neither when that began after the agreement.
    at_its_files(&w, 0, &json!({ "roots": [w.at("data")], "homes": [home] })).await;
    exec(&w.pool, &chat).await;
    w.restart();
    super::sweep(&w.state).await;
    let shown = w.preview().await;
    assert_eq!(
        (&shown["state"], &shown["left"]),
        (&json!("done"), &json!([])),
        "{shown}"
    );
    assert!(!home.is_symlink() && theirs.join("work.rs").exists());
    w.end().await;
}

/// The link that is the workspace's folder stays when a path of something else
/// leads through it. Only the link is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_linked_home_that_others_work_in_stays() {
    for below in ["", "files/theirs"] {
        let mut w = World::small().await;
        let home = w.home(GOES);
        write(&w.at("disk/files/theirs/work.rs"));
        std::fs::create_dir_all(home.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(w.at("disk"), &home).unwrap();
        let path = format!("{}/{below}", home.display());
        let chat = format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context)
               VALUES ('{}', '{BOB}', '{}', 'webchat', 'b', jsonb_build_object('projectPath', '{}'))",
            BOBS.id("sessions"),
            BOBS.ws(),
            path.trim_end_matches('/')
        );
        exec(&w.pool, &chat).await;
        let shown = w.preview().await;
        let told = json!({ "kind": "repository", "label": home });
        assert!(
            shown["stays"].as_array().unwrap().contains(&told),
            "{shown}"
        );
        assert!(!shown.to_string().contains("theirs"), "{shown}");
        // Somebody began to use it after the agreement.
        at_its_files(&w, 0, &json!({ "roots": [w.at("data")], "homes": [home] })).await;
        exec(&w.pool, &chat).await;
        w.restart();
        super::sweep(&w.state).await;
        let shown = w.preview().await;
        assert_eq!(
            (&shown["state"], &shown["left"]),
            (
                &json!("done"),
                &json!([format!("{} (something else uses it now)", home.display())])
            ),
            "{shown}"
        );
        assert!(home.is_symlink() && home.join("files/theirs/work.rs").exists());
        w.end().await;
    }
}

/// A deletion that has been at its files for 8 days, `attempts` times.
async fn at_its_files(w: &World, attempts: i32, work: &Value) {
    marked(w, "files").await;
    exec(&w.pool, &format!(
        "DELETE FROM sessions; DELETE FROM workspaces WHERE id = '{}';
         UPDATE workspace_deletions SET created_at = now() - interval '20 days', files_at = now() - interval '8 days',
                tried_at = now() - interval '8 days', attempts = {attempts}, work = '{work}';",
        GOES.ws())).await;
}

const NOW: &str = "SELECT state || attempts || (work = '{}')::text FROM workspace_deletions";

/// Files nobody can remove are given up in the end, and still named.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_that_never_go_are_left_to_the_owner() {
    let mut w = World::small().await;
    let day = w.at("2026-12-01.jsonl");
    write(&day.join("x"));
    let work = json!({ "roots": [w.at("data")], "trajectories": [day], "homes": [w.home(GOES)] });
    at_its_files(&w, 2, &work).await;
    w.restart();
    // A server that was off for so long did not try.
    for _ in 0..3 {
        super::sweep(&w.state).await;
    }
    assert_eq!(w.texts(NOW).await, ["files3false"]);
    exec(
        &w.pool,
        "UPDATE workspace_deletions SET attempts = 9, tried_at = now() - interval '1 day'",
    )
    .await;
    for _ in 0..2 {
        super::sweep(&w.state).await;
    }
    assert_eq!(w.texts(NOW).await, ["done10false"]);
    // Tried once more, and not a second time.
    exec(
        &w.pool,
        "UPDATE workspace_deletions SET tried_at = now() - interval '1 day'",
    )
    .await;
    super::sweep(&w.state).await;
    assert_eq!(w.texts(NOW).await, ["done10true"]);
    let shown = w.preview().await;
    assert_eq!(
        (&shown["state"], &shown["name"], &shown["failing"]),
        (&json!("done"), &json!("Work"), &json!(true))
    );
    assert_eq!(shown["left"], json!([day]));
    assert!(!w.home(GOES).exists());
    w.end().await;
}

/// What is on a disk that is not there is named and does not count as removed;
/// everything else goes. A disk that never comes back ends the deletion too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_that_is_gone_is_left_to_the_owner() {
    let mut w = World::small().await;
    let artifact = GOES.id("artifacts");
    let (home, bundle) = (w.at("disk/home"), w.at("bundles").join(&artifact));
    let document = w.at("disk/documents/a.pdf");
    // Nobody saw anything in `disk/never`.
    let work = json!({
        "roots": [w.at("data"), w.at("disk"), w.at("bundles")], "there": [home, bundle],
        "homes": [w.home(GOES), home, w.at("disk/never")], "bundles": w.at("bundles"), "going": [["artifact", artifact]],
        "documentsRoot": w.at("disk/documents"), "documents": [document],
    });
    let left = json!([bundle, document, home]);
    at_its_files(&w, 8, &work).await;
    w.restart();
    super::sweep(&w.state).await;
    let shown = w.preview().await;
    assert_eq!(
        (&shown["state"], &shown["left"], &shown["failing"]),
        (&json!("cleaning"), &left, &json!(true)),
        "{shown}"
    );
    assert!(!w.home(GOES).exists(), "it is on a disk that is there");
    for _ in 0..2 {
        exec(
            &w.pool,
            "UPDATE workspace_deletions SET tried_at = now() - interval '1 day'",
        )
        .await;
        super::sweep(&w.state).await;
    }
    assert_eq!(w.texts(NOW).await, ["done10true"]);
    assert_eq!(w.preview().await["left"], left);
    exec(
        &w.pool,
        "UPDATE workspace_deletions SET finished_at = now() - interval '31 days'",
    )
    .await;
    super::sweep(&w.state).await;
    assert!(w.texts(NOW).await.is_empty());
    w.end().await;
}

/// A disk that comes back is cleaned; one that goes when everything was
/// removed holds nothing that anybody knows of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_that_comes_back_is_cleaned() {
    let w = World::small().await;
    write(&w.home(GOES).join("files/a.txt"));
    std::fs::rename(w.at("data"), w.at("away")).unwrap();
    let shown = w.delete_now().await;
    assert_eq!(
        (&shown["state"], &shown["left"]),
        (&json!("cleaning"), &json!([w.home(GOES)])),
        "{shown}"
    );
    std::fs::rename(w.at("away"), w.at("data")).unwrap();
    w.sweep_until_done().await;
    assert!(!w.home(GOES).exists());
    std::fs::rename(w.at("data"), w.at("away")).unwrap();
    super::sweep(&w.state).await;
    let shown = w.preview().await;
    assert_eq!(
        (&shown["state"], &shown["left"], &shown["failing"]),
        (&json!("done"), &json!([]), &json!(false)),
        "{shown}"
    );
    assert_eq!(w.texts(NOW).await, ["done0true"]);
    w.end().await;
}

/// A disk that was away when a try began is not cleaned in it, also when it is
/// back: what others use there was looked for without it.
#[test]
fn a_disk_that_comes_back_during_a_try_waits_for_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let (users, bundles) = (dir.path().join("data/users"), dir.path().join("bundles"));
    let (home, day) = (users.join("a/ws"), dir.path().join("data/day.jsonl"));
    write(&home.join("work.rs"));
    write(&day);
    write(&bundles.join("one/a.html"));
    let mut work: super::Work = serde_json::from_value(json!({
        "there": [home], "homes": [home], "trajectories": [day],
        "bundles": bundles, "going": [["artifact", "one"], ["session", "s"]],
    }))
    .unwrap();
    let left = super::remove_listed(&mut work, &[users], &[]);
    assert_eq!(left, [day.clone(), home.clone()]);
    assert!(home.join("work.rs").exists() && !bundles.join("one").exists());
    assert_eq!(std::fs::read_to_string(&day).unwrap(), "text");
    assert!(work.there.contains(&home) && work.trajectories == [day]);
}

/// What was on a disk that went away during a try is not believed to be gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_that_goes_during_a_try_is_told() {
    let mut w = World::small().await;
    // The home goes first, and here the root of the documents with it.
    let root = w.home(GOES).join("files/disk");
    let document = root.join("a.pdf");
    let work = json!({
        "roots": [root], "homes": [w.home(GOES)], "documentsRoot": root, "documents": [document],
    });
    at_its_files(&w, 0, &work).await;
    write(&document);
    w.restart();
    super::sweep(&w.state).await;
    let shown = w.preview().await;
    assert_eq!(
        (&shown["state"], &shown["left"]),
        (&json!("cleaning"), &json!([document])),
        "{shown}"
    );
    assert!(!w.home(GOES).exists());
    w.end().await;
}

/// A link that is the workspace's folder and leads nowhere is named as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dangling_home_that_others_use_is_named() {
    let mut w = World::small().await;
    let home = w.home(GOES);
    at_its_files(&w, 0, &json!({ "roots": [w.at("data")], "homes": [home] })).await;
    std::fs::remove_dir_all(&home).unwrap();
    std::os::unix::fs::symlink(w.at("nowhere"), &home).unwrap();
    exec(
        &w.pool,
        &format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context)
           VALUES ('{}', '{BOB}', '{}', 'webchat', 'b', jsonb_build_object('projectPath', '{}'))",
            BOBS.id("sessions"),
            BOBS.ws(),
            home.display()
        ),
    )
    .await;
    w.restart();
    super::sweep(&w.state).await;
    let shown = w.preview().await;
    assert_eq!(
        (&shown["state"], &shown["left"]),
        (
            &json!("done"),
            &json!([format!("{} (something else uses it now)", home.display())])
        ),
        "{shown}"
    );
    assert!(home.is_symlink());
    w.end().await;
}

/// A link in the workspace's folder that others work through stays, and only
/// the link is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_in_the_home_that_others_work_through_stays() {
    let w = World::small().await;
    let files = w.home(GOES).join("files");
    write(&w.at("disk/theirs/work.rs"));
    write(&files.join("a.txt"));
    for link in ["link", "own", "unused"] {
        std::os::unix::fs::symlink(w.at("disk"), files.join(link)).unwrap();
    }
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context)
           VALUES ('{}', '{BOB}', '{}', 'webchat', 'b', jsonb_build_object('projectPath', '{}'));
         INSERT INTO workspace_repos (user_id, workspace_id, name, root_path) VALUES ('{ALICE}', '{}', 'own', '{}');",
        BOBS.id("sessions"), BOBS.ws(), files.join("link/theirs").display(),
        GOES.ws(), files.join("own/mine").display())).await;
    let shown = w.preview().await;
    let told = json!({ "kind": "repository", "label": files.join("link") });
    assert!(
        shown["stays"].as_array().unwrap().contains(&told),
        "{shown}"
    );
    assert!(!shown.to_string().contains("theirs"), "{shown}");
    let shown = w.delete_now().await;
    assert_eq!(
        (&shown["state"], &shown["left"]),
        (&json!("done"), &json!([])),
        "{shown}"
    );
    assert!(files.join("link/theirs/work.rs").exists() && files.join("own").is_symlink());
    assert!(!files.join("a.txt").exists() && !files.join("unused").is_symlink());
    w.end().await;
}

/// That the workspace's folder is a link is seen once its disk is back: the
/// uploads behind it stay, as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_behind_a_link_stay_after_the_disk_was_away() {
    let w = World::small().await;
    let (home, chat) = (w.home(GOES), GOES.id("sessions"));
    let upload = format!("files/.octipus/attachments/{chat}/a.png");
    write(&w.at("target").join(&upload));
    std::fs::create_dir_all(home.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(w.at("target"), &home).unwrap();
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{chat}', '{ALICE}', '{}', 'webchat', 'c')",
        GOES.ws())).await;
    std::fs::rename(w.at("data"), w.at("away")).unwrap();
    assert_eq!(w.delete_now().await["state"], "cleaning");
    std::fs::rename(w.at("away"), w.at("data")).unwrap();
    w.sweep_until_done().await;
    assert!(!home.is_symlink() && w.at("target").join(&upload).exists());
    w.end().await;
}

/// The pass for late files that fails itself waits longer each time, and ends.
/// It says that nobody looked, not that files could not be removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_pass_that_always_fails_ends() {
    let mut w = World::small().await;
    at_its_files(&w, 0, &json!([1])).await;
    exec(
        &w.pool,
        "UPDATE workspace_deletions SET state = 'done', finished_at = now() - interval '8 days'",
    )
    .await;
    w.restart();
    for _ in 0..2 {
        super::sweep(&w.state).await;
    }
    assert_eq!(w.texts(NOW).await, ["done1false"]);
    exec(
        &w.pool,
        "UPDATE workspace_deletions SET attempts = 9, tried_at = now() - interval '1 day'",
    )
    .await;
    super::sweep(&w.state).await;
    assert_eq!(w.texts(NOW).await, ["done10true"]);
    let shown = w.preview().await;
    assert_eq!(
        (&shown["left"], &shown["failing"]),
        (&json!([super::NOT_LOOKED]), &json!(true))
    );
    w.end().await;
}

/// After files were given up, that pass has its own days.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_late_pass_after_giving_up_has_its_own_days() {
    let mut w = World::small().await;
    let day = w.at("2026-12-01.jsonl");
    write(&day.join("x"));
    at_its_files(&w, 9, &json!({ "trajectories": [day] })).await;
    w.restart();
    super::sweep(&w.state).await;
    assert_eq!(w.texts(NOW).await, ["done10false"]);
    exec(&w.pool, "UPDATE workspace_deletions SET work = '[1]'").await;
    w.sweep_later().await;
    assert_eq!(w.texts(NOW).await, ["done10false"], "not due yet");
    for (days, now) in [(1, "done11false"), (8, "done12true")] {
        exec(&w.pool, &format!(
            "UPDATE workspace_deletions SET tried_at = now() - interval '1 day', finished_at = now() - interval '{days} days'"
        )).await;
        super::sweep(&w.state).await;
        assert_eq!(w.texts(NOW).await, [now]);
        assert_eq!(
            w.preview().await["left"],
            json!([day, super::NOT_LOOKED]),
            "once"
        );
    }
    w.end().await;
}

/// The owner can stop the work first: the workspace stays and can be used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_work_can_be_stopped_without_deleting() {
    let w = World::small().await;
    let ws = GOES.ws();
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{0}', '{ALICE}', '{ws}', 'webchat', 'c');
         INSERT INTO background_jobs (kind, status, user_id, workspace_id, title) VALUES ('learning', 'queued', '{ALICE}', '{ws}', 'queued');
         INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status) VALUES
           ('{1}', 'a', '{0}', '{ALICE}', '{ws}', 'P', 'custom', 'awaiting_approval');
         INSERT INTO companion_goals (user_id, workspace_id, request_key, title, request, outcome, acceptance_criteria, state)
           VALUES ('{ALICE}', '{ws}', gen_random_uuid(), 'G', 'r', 'o', '[\"a\"]', 'active');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{2}', '{ALICE}', '{3}', 'webchat', 'h');
         INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status) VALUES
           ('{4}', 'a', '{2}', '{ALICE}', '{3}', 'Other', 'custom', 'awaiting_approval');
         INSERT INTO hooks (user_id, workspace_id, session_id, name, trigger, trigger_config, action, action_config)
           SELECT '{ALICE}', '{ws}', '{2}', 'H', (enum_range(NULL::trigger_type))[1], '{{}}', (enum_range(NULL::action_type))[1], '{{}}';",
        GOES.id("sessions"), GOES.id("pipelines"), HOME.id("sessions"), HOME.ws(), HOME.id("pipelines"))).await;
    let path = format!("{}/deletion/stop", uri(GOES));
    let (status, body) = w.send("POST", &path, "bob", BOBS, None).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::NOT_FOUND, &json!("workspace_not_found"))
    );
    let (status, body) = w.send("POST", &path, "mcp", HOME, None).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("in_person_required"))
    );
    assert_eq!(w.preview().await["running"]["pipelines"], 1);
    exec(&w.pool, &format!(
        "INSERT INTO agent_approvals (id, user_id, session_id, agent_id, boot_id, summary, question, options) VALUES
           (gen_random_uuid(), '{ALICE}', '{}', 'a', '{}', '', '{{\"no', '7')",
        GOES.id("sessions"), w.state.approvals.boot)).await;
    let (status, body) = w.send("POST", &path, "alice", GOES, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let why = [
        "SELECT error FROM background_jobs",
        "SELECT to_jsonb(p)::text FROM pipelines p WHERE title = 'P'",
    ];
    assert_eq!(
        w.texts(why[0]).await,
        ["The owner stopped the work in the workspace."]
    );
    assert_eq!(
        w.texts("SELECT status || ': ' || response FROM agent_approvals")
            .await,
        ["expired: The owner stopped the work in the workspace."],
        "also a question that cannot be read"
    );
    let pipeline = w.texts(why[1]).await.concat();
    assert!(
        pipeline.contains("workspace_stopped") && !pipeline.contains("deleted"),
        "{pipeline}"
    );
    assert_eq!(
        body["running"],
        json!({ "chats": 0, "agents": 0, "pipelines": 0, "jobs": 0, "scans": 0, "companion": false })
    );
    assert_eq!(body, w.preview().await);
    assert_eq!(
        w.texts("SELECT status::text FROM pipelines WHERE title = 'Other'")
            .await,
        ["awaiting_approval"],
        "a chat of another workspace goes on, also when a schedule writes there"
    );
    exec(&w.pool, &format!(
        "INSERT INTO companion_settings (user_id, workspace_id) VALUES ('{ALICE}', '{ws}') ON CONFLICT DO NOTHING;
         INSERT INTO companion_wakes (settings_id, session_id, status, event_seqs, lease_token, lease_until)
           SELECT id, '{}', 'running', '[]', gen_random_uuid(), now() + interval '1 hour' FROM companion_settings WHERE workspace_id = '{ws}';",
        GOES.id("sessions"))).await;
    assert_eq!(w.preview().await["running"]["companion"], true);
    exec(&w.pool, "UPDATE companion_wakes SET lease_until = now()").await;
    assert!(
        w.texts("SELECT state FROM workspace_deletions")
            .await
            .is_empty()
    );
    let (status, body) = w.delete(&body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(w.settled().await["state"], "done");
    w.end().await;
}

/// Asked while another request is just agreeing, the preview waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_told_while_somebody_agrees_is_true() {
    let w = World::small().await;
    let mut agreeing = w.pool.begin().await.unwrap();
    let id = GOES.ws();
    for sql in [
        format!("SELECT 1 FROM workspaces WHERE id = '{id}' FOR UPDATE"),
        format!("UPDATE workspaces SET kind = 'deleting' WHERE id = '{id}'"),
        format!(
            "INSERT INTO workspace_deletions (workspace_id, user_id, name, files_dir, digest) VALUES ('{id}', '{ALICE}', 'Work', '{id}', 'x')"
        ),
    ] {
        sqlx::query(AssertSqlSafe(sql))
            .execute(&mut *agreeing)
            .await
            .unwrap();
    }
    let agree = async {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        agreeing.commit().await.unwrap();
    };
    let (shown, ()) = tokio::join!(w.preview(), agree);
    assert_eq!(shown["state"], "stopping");
    w.end().await;
}

/// A default that is being deleted by the time it is chosen: the old one stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_default_workspace_is_never_lost_to_a_deletion() {
    let w = World::small().await;
    let mut agreeing = w.pool.begin().await.unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE workspaces SET kind = 'deleting' WHERE id = '{}'",
        GOES.ws()
    )))
    .execute(&mut *agreeing)
    .await
    .unwrap();
    let agree = async {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        agreeing.commit().await.unwrap();
    };
    let path = format!("{}/default", uri(GOES));
    let ((status, body), ()) =
        tokio::join!(w.send("POST", &path, "alice", HOME, Some(json!({}))), agree);
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        w.texts(&format!(
            "SELECT id::text FROM workspaces WHERE is_default AND user_id = '{ALICE}'"
        ))
        .await,
        [HOME.ws()]
    );
    w.end().await;
}

/// Thousands of chats, each with uploads: no message is compared with every
/// name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_workspace_is_deleted_in_time() {
    let w = World::small().await;
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
           SELECT gen_random_uuid(), '{ALICE}', CASE WHEN n % 2 = 0 THEN '{}'::uuid ELSE '{}'::uuid END, 'webchat', 'c' || n FROM generate_series(1, 8000) n;
         INSERT INTO messages (session_id, role, content, metadata)
           SELECT s.id, 'user', repeat('word ', 200) || 'See .octipus/attachments/' || s.id || '/a.png',
                  jsonb_build_object('attachments', jsonb_build_array(jsonb_build_object('path', '.octipus/attachments/' || gen_random_uuid() || '/a.png')))
             FROM sessions s, generate_series(1, 5);",
        GOES.ws(), HOME.ws())).await;
    let shown = w.preview().await;
    assert_eq!(shown["counts"], json!([{ "kind": "chats", "count": 4000 }]));
    let start = std::time::Instant::now();
    assert_eq!(w.delete_now().await["state"], "done");
    let took = start.elapsed();
    assert!(took.as_secs() < 30, "{took:?}");
    assert_eq!(
        w.texts("SELECT count(*)::text FROM messages").await,
        ["20000"]
    );
    w.end().await;
}

/// A scan that files a folder counts as work, and once the owner agreed it
/// removes no file any more: the document it became goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scan_removes_no_file_of_a_workspace_that_goes() {
    use crate::routes::scan_folders::steps;
    let w = World::small().await;
    let folder = GOES.id("scan_folders");
    let inbox = w.at("inbox");
    exec(&w.pool, &format!(
        "INSERT INTO scan_folders (id, user_id, workspace_id, path, label) VALUES ('{folder}', '{ALICE}', '{}', '{}', 'Inbox')",
        GOES.ws(), inbox.display())).await;
    write(&inbox.join("before.txt"));
    write(&inbox.join("after.txt"));
    steps::cancelled(&w.state, &folder, &inbox).await;
    assert_eq!(w.preview().await["running"]["scans"], 0);
    steps::begin(&folder);
    assert_eq!(w.preview().await["running"]["scans"], 1);
    let (status, _) = w.delete(&w.preview().await).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(
        steps::remove(&w.pool, &folder, &inbox.join("after.txt"))
            .await
            .is_err()
    );
    let after = w.settled().await;
    assert!(
        after.get("digest").is_some(),
        "the scan did not end: {after}"
    );
    // The workspace is as before, and so is its folder.
    steps::remove(&w.pool, &folder, &inbox.join("before.txt"))
        .await
        .unwrap();
    assert!(!inbox.join("before.txt").exists());
    steps::end(&folder);
    assert_eq!(w.delete_now().await["state"], "done");
    assert!(
        steps::remove(&w.pool, &folder, &inbox.join("after.txt"))
            .await
            .is_err()
    );
    assert!(inbox.join("after.txt").exists());
    w.end().await;
}

/// The data folder is a link to another disk: what stays is named as people
/// wrote it or as the disk has it, and stays either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_stays_is_found_behind_a_linked_data_folder() {
    let mut w = World::small().await;
    std::fs::rename(w.at("data"), w.at("disk")).unwrap();
    std::os::unix::fs::symlink(w.at("disk"), w.at("data")).unwrap();
    let files = w.home(GOES).join("files");
    let stays = [
        "listed",
        "listed-real",
        "others",
        "others-real",
        "environment",
        "chat",
    ];
    for name in stays {
        write(&files.join(name).join("work.rs"));
    }
    write(&files.join("a.txt"));
    let disk = files.canonicalize().unwrap();
    let real = |name: &str| disk.join(name);
    let chat = GOES.id("sessions");
    let upload = w.at("project").join(format!(".octipus/attachments/{chat}"));
    write(&upload.join("unpacked/.git/HEAD"));
    write(&upload.join("unpacked/work.rs"));
    write(&upload.join("a.png"));
    write(&upload.join("listed/work.rs"));
    exec(&w.pool, &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context) VALUES
           ('{chat}', '{ALICE}', '{goes}', 'webchat', 'c', jsonb_build_object('projectPath', '{project}')),
           ('{other}', '{ALICE}', '{home}', 'webchat', 'h', jsonb_build_object('projectPath', '{in_chat}'));
         INSERT INTO workspace_repos (user_id, workspace_id, name, root_path) VALUES
           ('{ALICE}', '{goes}', 'listed', '{listed}'), ('{ALICE}', '{goes}', 'listed-real', '{listed_real}'),
           ('{ALICE}', '{goes}', 'in-upload', '{in_upload}'), ('{ALICE}', '{home}', 'others', '{others}'),
           ('{ALICE}', NULL, 'others-real', '{others_real}');
         INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', '{environments}', 'json', 'security');",
        goes = GOES.ws(), home = HOME.ws(), other = HOME.id("sessions"),
        project = w.at("project").display(), in_chat = files.join("chat").display(),
        listed = files.join("listed").display(), others = files.join("others").display(),
        others_real = real("others-real").display(), listed_real = real("listed-real").display(),
        in_upload = upload.join("listed").display(),
        environments = json!([{ "id": "e", "name": "e", "userId": BOB, "backend": "host", "enabled": true,
            "roots": [files.join("environment")] }]))).await;
    w.restart();
    let shown = w.preview().await;
    let labels: Vec<&str> = shown["stays"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["label"].as_str())
        .collect();
    assert!(
        labels.iter().any(|l| l.ends_with("/unpacked")),
        "a repository in an upload is named: {labels:?}"
    );
    // Its disk is away while the owner agrees and the entries go.
    std::fs::rename(w.at("disk"), w.at("unplugged")).unwrap();
    let shown = w.delete_now().await;
    assert_eq!(
        (&shown["state"], &shown["left"]),
        (
            &json!("cleaning"),
            &json!([w.home(GOES), real("listed-real/.octipus")])
        ),
        "{shown}"
    );
    std::fs::rename(w.at("unplugged"), w.at("disk")).unwrap();
    w.sweep_until_done().await;
    assert_eq!(
        w.preview().await["left"],
        json!([format!(
            "{} (something else uses it now)",
            real("others-real").display()
        )]),
        "nobody could tell its owner before"
    );
    for name in stays {
        assert!(files.join(name).join("work.rs").exists(), "{name}");
    }
    assert!(!files.join("a.txt").exists());
    assert!(upload.join("listed/work.rs").exists());
    assert!(upload.join("unpacked/work.rs").exists() && !upload.join("a.png").exists());
    w.end().await;
}

/// The name of a file is not unique: one that something else names by the time
/// of a try stays, whoever wrote it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_somebody_names_by_then_stays() {
    let mut w = World::small().await;
    marked(&w, "files").await;
    let (project, documents) = (w.at("project"), w.at("documents"));
    let output = |n: &str| format!("tool-output/call_{n}.txt");
    let names = [
        "chat", "note", "task", "artifact", "schedule", "comment", "fact", "record", "nobody",
    ]
    .map(output);
    for name in &names {
        write(&project.join(".octipus").join(name));
    }
    let stored = ["again.pdf", "gone.pdf"].map(|n| documents.join(n));
    for document in &stored {
        write(document);
    }
    exec(&w.pool, &format!(
        "DELETE FROM sessions; DELETE FROM workspaces WHERE id = '{goes}';
         UPDATE workspace_deletions SET work = '{work}';
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES ('{chat}', '{ALICE}', '{home}', 'webchat', 'c');
         INSERT INTO messages (session_id, role, content) VALUES ('{chat}', 'tool', 'saved at /p/.octipus/{0} ');
         INSERT INTO notes (user_id, slug, title, body, body_sha256) VALUES ('{ALICE}', 'n', 'N', 'See .octipus/{1}.', 'x');
         INSERT INTO tasks (user_id, workspace_id, title, notes) VALUES ('{ALICE}', '{home}', 'T', '.octipus/{2}');
         INSERT INTO artifacts (id, slug, workspace_id, created_by_user_id, title, type) VALUES ('{artifact}', 'a', '{home}', '{ALICE}', 'A', (enum_range(NULL::artifact_type))[1]);
         INSERT INTO artifact_versions (artifact_id, html_template) VALUES ('{artifact}', '<img src=\".octipus/{3}\">');
         INSERT INTO hooks (user_id, workspace_id, name, trigger, trigger_config, action, action_config) VALUES
           ('{ALICE}', '{home}', 'H', 'schedule', '{{}}', 'spawn_agent', '{{\"agentPrompt\":\"Read .octipus/{4}\"}}');
         INSERT INTO task_comments (task_id, user_id, author_kind, author_ref, body) SELECT id, user_id, 'user', user_id::text, 'See .octipus/{5}' FROM tasks;
         INSERT INTO memories (user_id, fact_type, content, embedding, embedding_version) VALUES ('{ALICE}', 'x', 'It is in .octipus/{6}', '[0.5]', 'x');
         INSERT INTO record_types (id, user_id, workspace_id, key, name) VALUES ('{artifact}', '{ALICE}', '{home}', 'k', 'K');
         INSERT INTO records (user_id, workspace_id, type_id, data) VALUES ('{ALICE}', '{home}', '{artifact}', '{{\"file\":\".octipus/{7}\"}}');
         INSERT INTO documents (user_id, filename, original_name, mime_type, size, storage_path) VALUES ('{ALICE}', 'x', 'x', 'x', 1, '{document}');",
        names[0], names[1], names[2], names[3], names[4], names[5], names[6], names[7],
        document = stored[0].display(), artifact = HOME.id("artifacts"), goes = GOES.ws(), home = HOME.ws(), chat = HOME.id("sessions"),
        work = json!({ "folders": [project], "kept": names, "documentsRoot": documents, "documents": stored }))).await;
    w.restart();
    super::sweep(&w.state).await;
    let there = names
        .clone()
        .map(|n| project.join(".octipus").join(n).exists());
    assert_eq!(there, std::array::from_fn(|i| i < 8), "{names:?}");
    assert_eq!(stored.each_ref().map(|d| d.exists()), [true, false]);
    let mut left = w.preview().await["left"].as_array().unwrap().clone();
    left.sort_by_key(ToString::to_string);
    let mut used: Vec<Value> = names[..8]
        .iter()
        .map(|n| project.join(".octipus").join(n))
        .chain([stored[0].clone()])
        .map(|p| json!(format!("{} (something else uses it now)", p.display())))
        .collect();
    used.sort_by_key(ToString::to_string);
    assert_eq!(left, used);
    w.end().await;
}

/// Whether this process has a worktrees folder of its own. If not, `name`
/// runs again in one that has: the folder is read from the environment.
fn with_own_worktrees(name: &str) -> bool {
    const RUN: &str = "OCTIPUS_TEST_OWN_WORKTREES";
    if std::env::var_os(RUN).is_some() {
        return true;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    std::fs::create_dir(home.join("trees")).unwrap();
    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("routes::workspace_deletion::pg_tests::{name}"),
            "--exact",
            "--nocapture",
        ])
        .env("OCTIPUS_WORKTREES_DIR", home.join("trees"))
        // The lanes of pipelines are below it.
        .env("HOME", &home)
        .env(RUN, "1")
        .status()
        .unwrap();
    assert!(run.success(), "{name} failed");
    false
}

/// A clean worktree goes, its branch and everything only it has stay. The
/// lanes of pipelines are where the product makes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worktree_goes_unless_something_is_only_in_it() {
    if !with_own_worktrees("a_worktree_goes_unless_something_is_only_in_it") {
        return;
    }
    let mut w = World::small().await;
    let run = |dir: &Path, args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap()
    };
    let git = |dir: &Path, args: &[&str]| {
        let run = run(dir, args);
        assert!(run.status.success(), "{args:?}: {run:?}");
        String::from_utf8(run.stdout).unwrap()
    };
    let repo = w.at("repo");
    write(&repo.join("a.rs"));
    std::fs::write(repo.join(".gitignore"), "build/\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "c"]);
    let trees = octipus_agent::swarm::worktrees_root();
    let lanes_home = crate::agent_host::pipeline_effects::lanes_home();
    let lanes =
        |run: &str| octipus_agent::pipeline_lanes::lanes_for(repo.clone(), &lanes_home, run);
    let add = |tree: &Path, branch: &str| {
        let tree = tree.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", branch, tree]);
        write(&Path::new(tree).join("build/out.o"));
    };
    // The chat, run and item of a worktree.
    let mut n = 0;
    let mut record = |id: &str, tree: &Path| {
        n += 1;
        format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{0}', '{ALICE}', '{1}', 'webchat', '{id}');
             INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status) VALUES
               ('{0}', 'a', '{0}', '{ALICE}', '{1}', 'P', 'custom', 'completed');
             INSERT INTO plan_items (pipeline_id, ordinal, title, lane) VALUES
               ('{0}', {n}, 'i', jsonb_build_object('worktree', jsonb_build_object('path', '{2}')));",
            GOES.id(id), GOES.ws(), tree.display())
    };
    let ids = [
        "clean", "dirty", "nested", "modules", "relative", "used", "taken", "moved",
    ];
    for id in ids {
        add(&trees.join(id), &format!("octipus/{id}"));
        exec(&w.pool, &record(id, &trees.join(id))).await;
    }
    std::fs::rename(trees.join("moved"), w.at("moved")).unwrap();
    std::os::unix::fs::symlink(w.at("moved"), trees.join("moved")).unwrap();
    let lane_ids = ["clean", "dirty", "locked", "later"];
    let lane = lane_ids.map(|id| lanes(&format!("{id}-0000-run")).path(&format!("{id}-0000-item")));
    for (id, tree) in lane_ids.iter().zip(&lane) {
        let branch = octipus_agent::pipeline_lanes::GitLanes::branch(&format!("{id}-0000-item"));
        add(tree, &branch);
        exec(&w.pool, &record(&format!("lane-{id}"), tree)).await;
    }
    write(&trees.join("dirty/new.rs"));
    write(&lane[1].join("new.rs"));
    // Git ignores it and says that the worktree is clean.
    write(&trees.join("nested/build/clone/unpushed.rs"));
    git(&trees.join("nested/build/clone"), &["init", "-q"]);
    std::fs::create_dir_all(repo.join(".git/worktrees/modules/modules/sub")).unwrap();
    // Git can link a worktree by a relative path.
    let up = "../".repeat(trees.join("relative").components().count() - 1);
    let link = format!("{up}{}", repo.display().to_string().trim_start_matches('/'));
    std::fs::write(
        trees.join("relative/.git"),
        format!("gitdir: {link}/.git/worktrees/relative\n"),
    )
    .unwrap();
    // A chat of another workspace works in a clean one.
    exec(
        &w.pool,
        &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context) VALUES
           ('{}', '{ALICE}', '{}', 'webchat', 'h', jsonb_build_object('projectPath', '{}'))",
        HOME.id("sessions"), HOME.ws(), trees.join("used").display()),
    )
    .await;
    let staying = |shown: &Value| -> Vec<Value> {
        let stays = shown["stays"].as_array().unwrap().iter();
        stays
            .filter(|s| s["kind"] == "worktree")
            .map(|s| s["label"].clone())
            .collect()
    };
    let mut told: Vec<PathBuf> = ["dirty", "modules", "nested", "used"]
        .iter()
        .map(|id| trees.join(id))
        .chain([lane[1].clone()])
        .collect();
    let sorted = |paths: &[PathBuf]| {
        let mut all: Vec<Value> = paths.iter().map(|p| json!(p)).collect();
        all.sort_by_key(ToString::to_string);
        all
    };
    let before = w.preview().await;
    let mut shown = staying(&before);
    shown.sort_by_key(ToString::to_string);
    assert_eq!(shown, sorted(&told));
    let goes = |shown: &Value| {
        let counts = shown["counts"].as_array().unwrap().iter();
        let mut goes = counts.filter(|c| c["kind"] == "worktrees");
        goes.next().map_or(Value::Null, |c| c["count"].clone())
    };
    assert_eq!(goes(&before), 7);
    // Which of them go is agreed to as well.
    exec(&w.pool, "ALTER TABLE plan_items ADD COLUMN was jsonb").await;
    exec(
        &w.pool,
        &format!(
            "UPDATE plan_items SET was = lane;
             UPDATE plan_items SET lane = jsonb_build_object('worktree', jsonb_build_object('path', '{}'))
              WHERE lane->'worktree'->>'path' = '{}';",
            trees.join("gone").display(),
            lane[3].display()
        ),
    )
    .await;
    let fewer = w.preview().await;
    assert_eq!(goes(&fewer), 6, "one that is not there does not go");
    assert_ne!(fewer["digest"], before["digest"]);
    exec(&w.pool, "UPDATE plan_items SET lane = was").await;
    assert_eq!(w.preview().await["digest"], before["digest"]);

    // Another one stays: that is agreed to again.
    write(&trees.join("clean/new.rs"));
    let (status, asked) = w.delete(&before).await;
    assert_eq!(status, StatusCode::CONFLICT, "{asked}");
    told.push(trees.join("clean"));
    let mut shown = staying(&asked["preview"]);
    shown.sort_by_key(ToString::to_string);
    assert_eq!(shown, sorted(&told));
    std::fs::remove_file(trees.join("clean/new.rs")).unwrap();

    // Git refuses to remove a locked one, whoever asks. Another gets its
    // first change only after it was shown.
    git(&repo, &["worktree", "lock", lane[2].to_str().unwrap()]);
    let before = w.preview().await;
    let digest = before["digest"].as_str().unwrap().to_owned();
    let t = super::Target {
        id: GOES.ws(),
        user_id: ALICE.into(),
        name: "Work dddddddd".into(),
        files_dir: GOES.ws(),
    };
    let lease = super::mark(&w.state, &w.pool, &t, &digest)
        .await
        .unwrap()
        .unwrap_or_else(|_| panic!("it changed"));
    write(&lane[3].join("new.rs"));
    std::fs::remove_file(trees.join("dirty/new.rs")).unwrap();
    // Another workspace begins to work in one that was to go, and in one that
    // was moved.
    exec(
        &w.pool,
        &format!(
        "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context) VALUES
           ('{0}', '{ALICE}', '{1}', 'webchat', 't', jsonb_build_object('projectPath', '{2}')),
           ('{3}', '{ALICE}', '{1}', 'webchat', 'm', jsonb_build_object('projectPath', '{4}'))",
        HOME.id("taken"), HOME.ws(), trees.join("taken").display(), HOME.id("moved"), w.at("moved/build").display()),
    )
    .await;
    super::agreed(&w.state, &t).await.unwrap();
    lease.release().await;
    let shown = w.preview().await;
    let mut left = shown["left"].as_array().unwrap().clone();
    left.sort_by_key(ToString::to_string);
    assert_eq!(
        (&shown["state"], left),
        (&json!("cleaning"), sorted(&lane[2..])),
        "{shown}"
    );
    assert!(!trees.join("clean").exists() && !trees.join("relative").exists());
    assert!(!lane[0].parent().unwrap().exists(), "nor its folder");
    for (stays, file) in [
        // It was shown to stay, so it does, also when it is clean by now.
        (trees.join("dirty"), "a.rs"),
        (trees.join("modules"), "build/out.o"),
        (trees.join("nested"), "build/clone/unpushed.rs"),
        (trees.join("used"), "build/out.o"),
        (trees.join("taken"), "build/out.o"),
        (trees.join("moved"), "build/out.o"),
        (lane[1].clone(), "new.rs"),
        (lane[2].clone(), "build/out.o"),
        (lane[3].clone(), "new.rs"),
    ] {
        assert!(stays.join(file).exists(), "{}", stays.display());
    }

    // Those that failed are still known while their disk is away.
    std::fs::rename(&lanes_home, w.at("lanes")).unwrap();
    w.restart();
    w.sweep_later().await;
    let shown = w.preview().await;
    let mut left = shown["left"].as_array().unwrap().clone();
    left.sort_by_key(ToString::to_string);
    assert_eq!(
        (&shown["state"], left),
        (&json!("cleaning"), sorted(&lane[2..])),
        "{shown}"
    );
    std::fs::rename(w.at("lanes"), &lanes_home).unwrap();

    // Once nothing is in the way any more the rest goes too.
    git(&repo, &["worktree", "unlock", lane[2].to_str().unwrap()]);
    std::fs::remove_file(lane[3].join("new.rs")).unwrap();
    w.restart();
    w.sweep_later().await;
    let shown = w.preview().await;
    let used = ["moved", "taken"].map(|id| {
        let tree = trees.join(id);
        format!("{} (something else uses it now)", tree.display())
    });
    assert_eq!(
        (&shown["state"], &shown["left"]),
        (&json!("done"), &json!(used))
    );
    assert!(!lane[2].exists() && !lane[3].exists() && lane[1].exists());
    let branches = git(&repo, &["branch", "--list", "octipus*"]);
    assert_eq!(
        branches.lines().count(),
        ids.len() + lane.len(),
        "{branches}"
    );
    w.end().await;
}

/// Whoever asks while it goes gets an answer each time, and never that there
/// was no such workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asked_at_any_moment_it_is_known() {
    let w = World::small().await;
    write(&w.home(GOES).join("files/a.txt"));
    let shown = w.preview().await;
    let ask = async {
        // `preview` takes no other answer than 200.
        while w.preview().await["state"] != "done" {}
    };
    let ((), (status, _), ()) = tokio::join!(ask, w.delete(&shown), async {
        while w.preview().await["state"] != "done" {}
    });
    assert_eq!(status, StatusCode::ACCEPTED);
    w.end().await;
}
