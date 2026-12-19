//! Swarm lane routing parity on a seeded registry: `resolveModel` (topic
//! and name shapes: personal, install, sponsor, space and install-access
//! rules), `resolveChildModel`'s routing (requested lane vs role lane,
//! executor only with a plan, unbound-lane and unknown-executor refusals,
//! the pre-spawn availability check) with the spawn's two refusals after
//! it, and `routeAroundUnavailable`, run through Node
//! (tests/swarm-lane-routing-peer.ts, the real `src/` modules) and through
//! `octipus_agent::swarm` on the same throwaway Postgres. Node's answer is
//! recorded in `fixtures/swarm-lane-routing.json` (`RECORD_SWARM_FIXTURE=1`)
//! and checked even when the peer is gone.
//!
//! Needs Docker; the Node comparison also needs the repository's
//! `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::HashMap;
use std::path::PathBuf;

use futures_util::future::BoxFuture;
use octipus_agent::swarm::{
    PreSpawn, PreSpawnRoute, Requester, RouteHost, SpaceRole, Target, resolve_by_name,
    resolve_by_topic, resolve_child_model, route_around_unavailable, route_refusal,
};
use octipus_models::registry::{ModelConfigRow, ModelRegistry, Sponsor};
use octipus_models::{BreakerStatus, CircuitState};
use serde_json::{Value, json};
use sqlx::PgPool;

const ADMIN: &str = "00000000-0000-4000-8000-00000000000a";
const MEMBER: &str = "00000000-0000-4000-8000-00000000000b";
const NO_INSTALL: &str = "00000000-0000-4000-8000-00000000000c";
const SPONSOR: &str = "00000000-0000-4000-8000-00000000000d";
const INACTIVE: &str = "00000000-0000-4000-8000-00000000000e";
const ORG: &str = "10000000-0000-4000-8000-000000000001";
const OPENED: i64 = 1_764_763_200_000;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/swarm-lane-routing.json")
}

/// `(name, provider, model_id, topic_roles, metadata, owner, org, enabled)`.
type Row = (
    &'static str,
    &'static str,
    &'static str,
    Value,
    Value,
    Option<&'static str>,
    Option<&'static str>,
    bool,
);

fn rows() -> Vec<Row> {
    let none = json!({});
    vec![
        (
            "build-primary",
            "openai",
            "gpt-b",
            json!({"build": "primary"}),
            none.clone(),
            None,
            None,
            true,
        ),
        (
            "build-backup",
            "anthropic",
            "claude-b",
            json!({"build": "backup"}),
            none.clone(),
            None,
            None,
            true,
        ),
        (
            "verify-cli",
            "cli",
            "cli/claude",
            json!({"verify": "primary"}),
            none.clone(),
            None,
            None,
            true,
        ),
        (
            "verify-shared",
            "cli",
            "cli/codex",
            json!({"verify": "backup"}),
            json!({"cliAgent": {"sharedUse": true}}),
            None,
            None,
            true,
        ),
        (
            "everyday-primary",
            "openai",
            "gpt-e",
            json!({"everyday": "primary"}),
            none.clone(),
            None,
            None,
            true,
        ),
        (
            "research-primary",
            "litellm",
            "ll-r",
            json!({"research": "primary"}),
            none.clone(),
            None,
            None,
            true,
        ),
        (
            "research-backup",
            "openai",
            "gpt-b2",
            json!({"research": "backup"}),
            none.clone(),
            None,
            None,
            true,
        ),
        (
            "exec-row",
            "ollama",
            "qwen-small",
            none.clone(),
            none.clone(),
            None,
            None,
            true,
        ),
        (
            "org-row",
            "openai",
            "gpt-org",
            none.clone(),
            none.clone(),
            None,
            Some(ORG),
            true,
        ),
        (
            "off-row",
            "openai",
            "gpt-off",
            none.clone(),
            none.clone(),
            None,
            None,
            false,
        ),
        (
            "u/m/mine",
            "openai",
            "gpt-p",
            none.clone(),
            none.clone(),
            Some(MEMBER),
            None,
            true,
        ),
        (
            "u/m/gptb",
            "openai",
            "gpt-b",
            none.clone(),
            none.clone(),
            Some(MEMBER),
            None,
            true,
        ),
        (
            "u/s/spons",
            "anthropic",
            "claude-s",
            none.clone(),
            none.clone(),
            Some(SPONSOR),
            None,
            true,
        ),
        (
            "u/s/cli",
            "cli",
            "cli/claude",
            none.clone(),
            none.clone(),
            Some(SPONSOR),
            None,
            true,
        ),
        (
            "u/n/aaa-off",
            "openai",
            "gpt-n0",
            none.clone(),
            none.clone(),
            Some(NO_INSTALL),
            None,
            false,
        ),
        (
            "u/n/own",
            "openai",
            "gpt-n",
            none.clone(),
            none,
            Some(NO_INSTALL),
            None,
            true,
        ),
    ]
}

const BINDINGS: [(&str, &str, &str); 4] = [
    (MEMBER, "build", "u/m/mine"),
    (SPONSOR, "everyday", "u/s/spons"),
    (SPONSOR, "verify", "u/s/cli"),
    (NO_INSTALL, "research", "u/n/own"),
];

const EXECUTORS: [(&str, &str); 4] = [
    ("build", "exec-row"),
    ("everyday", "missing-row"),
    ("verify", "qwen-small"),
    ("research", "ext/demo:fast"),
];

async fn seed(pool: &PgPool) {
    let users = format!(
        "DELETE FROM model_config; DELETE FROM topics_config;
         INSERT INTO users (id, username, email, is_admin, is_active, install_models) VALUES
           ('{ADMIN}', 'admin', 'admin@example.test', true, true, true),
           ('{MEMBER}', 'member', 'member@example.test', false, true, true),
           ('{NO_INSTALL}', 'noinstall', 'noinstall@example.test', false, true, false),
           ('{SPONSOR}', 'sponsor', 'sponsor@example.test', false, true, true),
           ('{INACTIVE}', 'inactive', 'inactive@example.test', true, false, true);
         INSERT INTO organizations (id, slug, name) VALUES ('{ORG}', 'o1', 'O1');
         INSERT INTO org_members (org_id, user_id) VALUES ('{ORG}', '{MEMBER}');"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(users))
        .execute(pool)
        .await
        .unwrap();
    for (name, provider, model_id, roles, metadata, owner, org, enabled) in rows() {
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, topic_roles, metadata,
                owner_user_id, org_id, is_enabled)
             VALUES ($1, $2, $3, $4::jsonb, $5::jsonb, $6::uuid, $7::uuid, $8)",
        )
        .bind(name)
        .bind(provider)
        .bind(model_id)
        .bind(roles.to_string())
        .bind(metadata.to_string())
        .bind(owner)
        .bind(org)
        .bind(enabled)
        .execute(pool)
        .await
        .unwrap();
    }
    for (user, topic, model) in BINDINGS {
        sqlx::query(
            "INSERT INTO user_model_bindings (user_id, topic, model_name) VALUES ($1::uuid, $2, $3)",
        )
        .bind(user)
        .bind(topic)
        .bind(model)
        .execute(pool)
        .await
        .unwrap();
    }
    for (topic, exec) in EXECUTORS {
        sqlx::query("INSERT INTO topics_config (topic, executor_model) VALUES ($1, $2)")
            .bind(topic)
            .bind(exec)
            .execute(pool)
            .await
            .unwrap();
    }
}

fn breaker(provider: &str, opened: Option<i64>, retry: bool) -> Value {
    json!({
        "provider": provider, "state": "open", "failures": 5, "successes": 0,
        "lastFailureAt": OPENED, "lastSuccessAt": null, "openedAt": opened,
        "nextRetryAt": if retry { opened.map(|o| o + 30_000) } else { None },
    })
}

fn who(user: Option<&str>) -> Value {
    json!({ "user": user })
}

fn ops() -> Vec<Value> {
    let space = |user: &str, role: &str| json!({"user": user, "inSpace": true, "role": role});
    let sponsored = |user: &str, models: &[&str]| json!({"user": user, "sponsor": {"userId": SPONSOR, "models": models}});
    let whos = vec![
        json!({}),
        who(Some("system")),
        who(Some(ADMIN)),
        who(Some(MEMBER)),
        who(Some(NO_INSTALL)),
        who(Some(SPONSOR)),
        who(Some(INACTIVE)),
        space(MEMBER, "editor"),
        space(MEMBER, "commenter"),
        space(SPONSOR, "owner"),
        sponsored(NO_INSTALL, &["u/s/spons"]),
        sponsored(MEMBER, &["u/s/spons", "u/s/cli"]),
        json!({"user": SPONSOR, "inSpace": true, "role": "editor", "sponsor": {"userId": SPONSOR, "models": ["u/s/cli"]}}),
    ];
    let mut ops = Vec::new();
    for w in &whos {
        for topic in [
            "build",
            "coding",
            "everyday",
            "verify",
            "qa",
            "research",
            "background",
            "image_generation",
        ] {
            for backup in [false, true] {
                ops.push(json!({"fn": "topic", "who": w, "topic": topic, "backup": backup}));
            }
        }
        if w["user"].is_string() && w["user"] != "system" {
            for name in [
                "build-primary",
                "gpt-b",
                "u/m/mine",
                "u/s/spons",
                "u/s/cli",
                "org-row",
                "gpt-org",
                "off-row",
                "ext/demo:fast",
                "nope",
                "cli/codex",
                "verify-cli",
                "verify-shared",
                "claude-s",
            ] {
                ops.push(json!({"fn": "name", "who": w, "name": name}));
            }
        }
    }

    let down = json!([
        breaker("openai", Some(OPENED), true),
        breaker("ext:demo:fast", None, false)
    ]);
    let child_whos = [
        json!({}),
        who(Some("system")),
        who(Some(MEMBER)),
        who(Some(NO_INSTALL)),
        sponsored(NO_INSTALL, &["u/s/spons"]),
        space(MEMBER, "commenter"),
    ];
    for w in &child_whos {
        for role in ["coding", "review", "research", "general", "writing"] {
            for plan in [false, true] {
                for lane in [
                    Value::Null,
                    json!("verify"),
                    json!("oauth/pkce"),
                    json!("background"),
                ] {
                    ops.push(json!({
                        "fn": "child", "who": w, "role": role, "plan": plan, "lane": lane,
                        "breakers": down,
                    }));
                }
            }
        }
    }
    let m = who(Some(MEMBER));
    let sys = who(Some("system"));
    let child = |w: &Value, role: &str, plan: bool, over: Value| {
        let mut op = json!({"fn": "child", "who": w, "role": role, "plan": plan, "lane": null});
        for (k, v) in over.as_object().unwrap() {
            op[k] = v.clone();
        }
        op
    };
    let anthropic_too = json!([
        breaker("openai", Some(OPENED), true),
        breaker("anthropic", Some(OPENED), false)
    ]);
    ops.extend([
        child(
            &sys,
            "coding",
            false,
            json!({"breakers": down, "allowBackup": false}),
        ),
        child(
            &sys,
            "coding",
            false,
            json!({"breakers": down, "skip": true}),
        ),
        child(&sys, "coding", false, json!({"breakers": anthropic_too})),
        child(
            &sys,
            "coding",
            false,
            json!({"breakers": [breaker("openai", None, false)]}),
        ),
        child(&sys, "review", false, json!({"cliMissing": ["cli/claude"]})),
        child(
            &sys,
            "review",
            false,
            json!({"cliMissing": ["cli/claude", "cli/codex"]}),
        ),
        child(
            &sys,
            "review",
            false,
            json!({"cliMissing": ["cli/claude"], "allowBackup": false}),
        ),
        child(
            &space(MEMBER, "editor"),
            "review",
            false,
            json!({"cliMissing": ["cli/claude"]}),
        ),
        child(&sys, "research", true, json!({"breakers": down})),
        child(&sys, "research", true, json!({})),
        child(
            &m,
            "research",
            true,
            json!({"breakers": down, "allowBackup": false}),
        ),
        child(&sys, "coding", false, json!({"primaryModel": "gpt-b"})),
        child(
            &sys,
            "coding",
            false,
            json!({"primaryModel": "build-primary"}),
        ),
        child(&sys, "coding", false, json!({"primaryModel": "claude-b"})),
        child(
            &sys,
            "coding",
            true,
            json!({"primaryModel": "build-primary"}),
        ),
        child(&sys, "coding", true, json!({"primaryModel": "exec-row"})),
        child(&m, "coding", true, json!({"primaryModel": "gpt-p"})),
        child(
            &sys,
            "coding",
            false,
            json!({"primaryModel": "nope", "breakers": down, "allowBackup": false}),
        ),
        child(
            &sys,
            "coding",
            false,
            json!({"breakers": down, "allowBackup": false, "primaryModel": "gpt-b"}),
        ),
        child(&sys, "nobody", false, json!({})),
        child(&sys, "everyday", true, json!({})),
        child(
            &sys,
            "general",
            true,
            json!({"lane": "build", "primaryModel": "x".repeat(600)}),
        ),
    ]);

    let t = |id: &str, name: &str, provider: Value| json!({"modelId": id, "name": name, "provider": provider});
    let route = |primary: Value, backup: Value, allow: bool, breakers: &Value, missing: Value| {
        json!({"fn": "route", "lane": "build", "primary": primary, "backup": backup,
               "allowBackup": allow, "breakers": breakers, "cliMissing": missing})
    };
    let none = json!([]);
    let no_cli = json!([]);
    ops.extend([
        route(
            t("gpt-b", "build-primary", json!("openai")),
            Value::Null,
            true,
            &none,
            no_cli.clone(),
        ),
        route(
            t("gpt-b", "build-primary", json!("openai")),
            Value::Null,
            true,
            &down,
            no_cli.clone(),
        ),
        route(
            t("gpt-b", "build-primary", json!("openai")),
            json!("throw"),
            true,
            &down,
            no_cli.clone(),
        ),
        route(
            t("gpt-b", "build-primary", json!("openai")),
            t("gpt-b", "", json!("openai")),
            true,
            &down,
            no_cli.clone(),
        ),
        route(
            t("gpt-b", "build-primary", json!("openai")),
            t("gpt-b", "build-primary", json!("openai")),
            true,
            &down,
            no_cli.clone(),
        ),
        route(
            t("gpt-b", "build-primary", json!("openai")),
            t("gpt-b", "other-row", json!("anthropic")),
            true,
            &down,
            no_cli.clone(),
        ),
        route(
            t("gpt-b", "build-primary", json!("openai")),
            t("gpt-b2", "research-backup", json!("openai")),
            true,
            &down,
            no_cli.clone(),
        ),
        route(
            t("gpt-b", "build-primary", json!("openai")),
            t("claude-b", "build-backup", Value::Null),
            true,
            &down,
            no_cli.clone(),
        ),
        route(
            t("gpt-b", "gpt-b", json!("openai")),
            Value::Null,
            false,
            &down,
            no_cli.clone(),
        ),
        route(
            t("ll-r", "research-primary", json!("litellm")),
            Value::Null,
            true,
            &json!([breaker("litellm", Some(OPENED), true)]),
            no_cli.clone(),
        ),
        route(
            t("ext/demo:fast", "ext/demo:fast", json!("openai")),
            Value::Null,
            true,
            &down,
            no_cli.clone(),
        ),
        route(
            t("cli/claude", "verify-cli", Value::Null),
            t("cli/codex", "verify-shared", json!("cli")),
            true,
            &none,
            json!(["cli/claude"]),
        ),
        route(
            t("cli/claude", "verify-cli", json!("cli")),
            t("cli/codex", "verify-shared", json!("cli")),
            true,
            &none,
            json!(["cli/claude", "cli/codex"]),
        ),
        route(
            t("cli/claude", "verify-cli", json!("openai")),
            Value::Null,
            true,
            &json!([breaker("openai", Some(OPENED), true)]),
            json!(["cli/claude"]),
        ),
        route(
            t("gpt-x", "build-primary", Value::Null),
            Value::Null,
            true,
            &down,
            no_cli,
        ),
    ]);
    ops
}

// ── The Rust side ───────────────────────────────────────────────────────

struct Host {
    /// model id → (binary, adapter has a space mode), as Node reports.
    tools: HashMap<String, (Option<String>, bool)>,
    missing: Vec<String>,
    breakers: Vec<BreakerStatus>,
}

impl RouteHost for Host {
    fn cli_binary(&self, model_id: &str) -> Option<String> {
        self.tools.get(model_id).and_then(|t| t.0.clone())
    }
    fn cli_space_mode(&self, model_id: &str) -> bool {
        self.tools.get(model_id).is_some_and(|t| t.1)
    }
    fn cli_installed<'a>(&'a self, binary: &'a str) -> BoxFuture<'a, bool> {
        let installed = !self
            .tools
            .iter()
            .any(|(id, t)| t.0.as_deref() == Some(binary) && self.missing.contains(id));
        Box::pin(async move { installed })
    }
    fn breaker(&self, key: &str) -> Option<BreakerStatus> {
        self.breakers.iter().find(|b| b.provider == key).cloned()
    }
    fn extension_provider_key(&self, name: &str) -> Option<String> {
        (name == "ext/demo:fast").then(|| "ext:demo:fast".to_owned())
    }
    fn executor_model(&self, lane: &str) -> Option<String> {
        EXECUTORS
            .iter()
            .find(|(l, _)| *l == lane)
            .map(|(_, e)| (*e).to_owned())
    }
}

fn host(facts: &Value, op: &Value) -> Host {
    let breakers = op["breakers"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|b| BreakerStatus {
                    provider: b["provider"].as_str().unwrap().to_owned(),
                    state: match b["state"].as_str().unwrap() {
                        "open" => CircuitState::Open,
                        "half_open" => CircuitState::HalfOpen,
                        _ => CircuitState::Closed,
                    },
                    failures: 5,
                    successes: 0,
                    last_failure_at: b["lastFailureAt"].as_i64(),
                    last_success_at: None,
                    opened_at: b["openedAt"].as_i64(),
                    next_retry_at: b["nextRetryAt"].as_i64(),
                })
                .collect()
        })
        .unwrap_or_default();
    Host {
        tools: facts
            .as_object()
            .unwrap()
            .iter()
            .map(|(id, f)| {
                (
                    id.clone(),
                    (
                        f["binary"].as_str().map(str::to_owned),
                        f["spaceMode"].as_bool().unwrap(),
                    ),
                )
            })
            .collect(),
        missing: op["cliMissing"]
            .as_array()
            .map(|a| a.iter().map(|v| v.as_str().unwrap().to_owned()).collect())
            .unwrap_or_default(),
        breakers,
    }
}

fn requester(w: &Value) -> Requester {
    Requester {
        user_id: w["user"].as_str().map(str::to_owned),
        in_space: w["inSpace"] == true,
        space_role: w["role"].as_str().map(|r| match r {
            "owner" => SpaceRole::Owner,
            "editor" => SpaceRole::Editor,
            "commenter" => SpaceRole::Commenter,
            "viewer" => SpaceRole::Viewer,
            _ => SpaceRole::Guest,
        }),
        sponsor: w["sponsor"].as_object().map(|s| Sponsor {
            user_id: s["userId"].as_str().unwrap().to_owned(),
            models: s["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m.as_str().unwrap().to_owned())
                .collect(),
        }),
    }
}

fn row(r: Result<Option<ModelConfigRow>, sqlx::Error>) -> Value {
    match r {
        Ok(r) => json!(r.map(|r| format!("{} ({})", r.name, r.model_id))),
        Err(e) => json!({"error": e.to_string()}),
    }
}

fn target(t: &Value) -> Target {
    Target {
        model_id: t["modelId"].as_str().unwrap().to_owned(),
        name: t["name"].as_str().unwrap().to_owned(),
        provider: t["provider"].as_str().map(str::to_owned),
    }
}

async fn rust(reg: &ModelRegistry, facts: &Value, op: &Value) -> Value {
    let h = host(facts, op);
    let who = requester(&op["who"]);
    match op["fn"].as_str().unwrap() {
        "topic" => row(resolve_by_topic(
            reg,
            &h,
            &who,
            op["topic"].as_str().unwrap(),
            op["backup"] == true,
        )
        .await),
        "name" => row(resolve_by_name(
            reg,
            &h,
            &who,
            who.user_id.as_deref().unwrap(),
            op["name"].as_str().unwrap(),
        )
        .await),
        "route" => {
            let backup = op["backup"].clone();
            let resolve = async move {
                match backup {
                    Value::Null => Ok(None),
                    Value::String(_) => Err("registry down".to_owned()),
                    b => Ok(Some(target(&b))),
                }
            };
            let r = route_around_unavailable(
                &h,
                op["lane"].as_str().unwrap(),
                &target(&op["primary"]),
                op["allowBackup"] == true,
                resolve,
            )
            .await;
            match r {
                PreSpawnRoute::Primary => json!({"route": "primary"}),
                PreSpawnRoute::Deny(reason) => json!({"route": "deny", "reason": reason}),
                PreSpawnRoute::Backup { target, reason } => {
                    let mut v = json!({"route": "backup", "modelId": target.model_id,
                                       "modelName": target.name, "reason": reason});
                    // Node echoes the backup's `provider`, `null` included.
                    if op["backup"].get("provider").is_some() {
                        v["provider"] = json!(target.provider);
                    }
                    v
                }
            }
        }
        "child" => {
            let r = resolve_child_model(
                reg,
                &h,
                &who,
                op["role"].as_str().unwrap(),
                op["plan"] == true,
                op["lane"].as_str(),
                PreSpawn {
                    allow_backup: op["allowBackup"] != false,
                    skip: op["skip"] == true,
                },
            )
            .await;
            match r {
                Err(e) => json!({ "error": e }),
                Ok(r) => {
                    let refusal =
                        route_refusal(reg, &h, &who, &r, op["primaryModel"].as_str()).await;
                    json!({
                        "model": r.model.model_id, "modelName": r.model.name, "lane": r.lane,
                        "routed": {"modelId": r.routed.model_id, "name": r.routed.name, "viaExecutor": r.via_executor},
                        "fallbackReason": r.fallback_reason, "unavailable": r.unavailable, "refusal": refusal,
                    })
                }
            }
        }
        f => panic!("unknown op {f}"),
    }
}

/// Database errors are compared by presence: the drivers word them apart.
/// (A `system` requester with a lane executor fails on the uuid cast in
/// both: Node passes `system` to `getModelByModelIdVisibleTo`.)
fn same(rust: &Value, node: &Value) -> bool {
    let db_error =
        |v: &Value, prefix: &str| v["error"].as_str().is_some_and(|e| e.starts_with(prefix));
    if db_error(rust, "error returned from database") && db_error(node, "Failed query") {
        return true;
    }
    rust == node
}

fn node(url: &str, ops: &[Value]) -> Value {
    // Too long for argv.
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), Value::Array(ops.to_vec()).to_string()).unwrap();
    let out = common::node_command(
        url,
        &common::repo_root().join("rust/crates/octipus-agent/tests/swarm-lane-routing-peer.ts"),
    )
    .arg(file.path())
    .output()
    .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "swarm lane routing peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

#[tokio::test]
async fn lane_routing_matches_node_on_a_seeded_registry() {
    let pg = common::Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&common::repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    let mut conn = pool.acquire().await.unwrap();
    octipus_db::migrate(&mut conn, &migrations).await.unwrap();
    drop(conn);
    seed(&pool).await;

    let reg = ModelRegistry::new(pool.clone());
    reg.register_extension(ModelConfigRow {
        id: "ext".to_owned(),
        name: "ext/demo:fast".to_owned(),
        provider: "openai".to_owned(),
        model_id: "ext/demo:fast".to_owned(),
        endpoint: None,
        api_key_ref: None,
        org_id: None,
        owner_user_id: None,
        max_tokens: 4096,
        context_window: 8192,
        supports_vision: false,
        supports_audio_input: false,
        supports_tools: true,
        supports_streaming: true,
        default_temperature: None,
        default_top_p: None,
        default_max_tokens: None,
        topics: None,
        priority: 0,
        topic_roles: json!({}),
        cost_per_input_token: 0.0,
        cost_per_output_token: 0.0,
        is_enabled: true,
        is_default: false,
        metadata: json!({}),
    });

    let ops = ops();
    let peer = common::node_reference().join("src/core/swarm/spawner.ts");
    let from_node = peer.exists().then(|| node(&pg.url, &ops));
    let recorded: Value = if std::env::var_os("RECORD_SWARM_FIXTURE").is_some() {
        let n = from_node.clone().expect("recording needs the Node peer");
        let mut text = serde_json::to_string_pretty(&n).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
        n
    } else {
        serde_json::from_str(
            &std::fs::read_to_string(fixture())
                .expect("fixtures/swarm-lane-routing.json (record with RECORD_SWARM_FIXTURE=1)"),
        )
        .unwrap()
    };
    let facts = &recorded["host"];
    let answers = recorded["answers"].as_array().unwrap();
    assert_eq!(answers.len(), ops.len(), "fixture and ops out of step");
    if let Some(n) = &from_node {
        assert_eq!(
            n, &recorded,
            "Node's answer drifted from the recorded fixture"
        );
    }
    let mut diffs = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        let r = rust(&reg, facts, op).await;
        if !same(&r, &answers[i]) {
            diffs.push(format!("op {i}: {op}\nrust: {r}\nnode: {}", answers[i]));
        }
    }
    pool.close().await;
    drop(pg);
    assert!(
        diffs.is_empty(),
        "{} ops differ:\n{}",
        diffs.len(),
        diffs.join("\n\n")
    );

    // Not degenerate: every branch the item ports shows up in Node's answer.
    let text = recorded.to_string();
    for needle in [
        "backup disabled by routePolicy",
        "no backup bound",
        "also unavailable",
        "not installed",
        "open since recently",
        "retry after 2025-12-03T12:00:30.000Z",
        "Planned children of the",
        "is bound to",
        "No model bound to the",
        "but no such model is registered",
        "No child was started; ask the user",
        "\"viaExecutor\":true",
        "u/s/spons (claude-s)",
        "u/n/own (gpt-n)",
        "u/m/mine (gpt-p)",
        "verify-shared (cli/codex)",
        "\"route\":\"backup\"",
        "…",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}
